use std::{collections::HashSet, time::Duration};

use k8s_openapi::{api::core::v1::Pod, jiff::Timestamp};
use kube::{Client, Config};
use thiserror::Error;
use tokio::{sync::mpsc, task::JoinSet};

use crate::{
    deployment_details::{
        DeploymentDetailsError, DeploymentSelection, owned_pods, read_deployment,
        validate_selection,
    },
    pod_logs::{
        PodLogError, PodLogOptions, TAIL_LINES, stream_current_snapshot, stream_with_client,
    },
    resources::{ResourceListError, client, dns_label, dns_subdomain, valid_resource_uid},
};

pub const MAX_AVAILABLE_SOURCES: usize = 128;
pub const MAX_SELECTED_SOURCES: usize = 4;
const MAX_LOG_BYTES: usize = 512 * 1024;
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeploymentLogSource {
    pub pod: String,
    pub pod_uid: String,
    pub container: String,
}

pub struct DeploymentLogSources {
    client: Client,
    deployment: DeploymentSelection,
    sources: Vec<DeploymentLogSource>,
    truncated: bool,
}

pub struct DeploymentLogSnapshot {
    pub source: DeploymentLogSource,
    pub lines: Vec<String>,
    pub error: Option<DeploymentLogSourceError>,
}

pub enum DeploymentLogUpdate {
    Line {
        source: usize,
        text: String,
    },
    Finished {
        source: usize,
        error: Option<DeploymentLogSourceError>,
    },
}

pub struct DeploymentLogLine<'a> {
    pub source: &'a DeploymentLogSource,
    pub text: &'a str,
    pub timestamp: Option<Timestamp>,
}

pub fn combined_snapshot_lines(snapshots: &[DeploymentLogSnapshot]) -> Vec<DeploymentLogLine<'_>> {
    let mut lines: Vec<_> = snapshots
        .iter()
        .flat_map(|snapshot| {
            snapshot.lines.iter().map(|text| DeploymentLogLine {
                source: &snapshot.source,
                text,
                timestamp: log_timestamp(text),
            })
        })
        .collect();
    lines.sort_by_key(|line| {
        (
            line.timestamp.is_none(),
            line.timestamp,
            line.source.pod.as_str(),
            line.source.container.as_str(),
            line.source.pod_uid.as_str(),
        )
    });
    lines
}

fn log_timestamp(line: &str) -> Option<Timestamp> {
    let (prefix, _) = line.split_once(' ')?;
    let [
        _,
        _,
        _,
        _,
        b'-',
        _,
        _,
        b'-',
        _,
        _,
        b'T' | b't',
        _,
        _,
        b':',
        _,
        _,
        b':',
        _,
        _,
        zone @ ..,
    ] = prefix.as_bytes()
    else {
        return None;
    };
    let zone = if let [b'.', fraction @ ..] = zone {
        let digits = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if !(1..=9).contains(&digits) {
            return None;
        }
        &fraction[digits..]
    } else {
        zone
    };
    if !matches!(zone, [b'Z' | b'z'] | [b'+' | b'-', _, _, b':', _, _]) {
        return None;
    }
    prefix.parse().ok()
}

#[derive(Debug, Error)]
pub enum DeploymentLogsError {
    #[error(transparent)]
    Deployment(#[from] DeploymentDetailsError),
    #[error(transparent)]
    Inventory(#[from] ResourceListError),
    #[error("Select between 1 and {MAX_SELECTED_SOURCES} distinct sources from this Deployment.")]
    InvalidSources,
    #[error("Could not finish loading the selected Deployment logs.")]
    TaskInterrupted,
}

#[derive(Debug, Error)]
pub enum DeploymentLogSourceError {
    #[error("The Pod or container changed. Refresh the Deployment log sources.")]
    SourceChanged,
    #[error("Reading the current container logs timed out.")]
    Timeout,
    #[error(transparent)]
    Log(#[from] PodLogError),
}

pub async fn list_deployment_log_sources(
    config: Config,
    deployment: &DeploymentSelection,
) -> Result<DeploymentLogSources, DeploymentLogsError> {
    list_sources(&client(config)?, deployment).await
}

pub(crate) async fn list_sources(
    client: &Client,
    deployment: &DeploymentSelection,
) -> Result<DeploymentLogSources, DeploymentLogsError> {
    validate_selection(client, deployment)?;
    let pods = verified_pods(client, deployment).await?;
    let mut sources = Vec::new();
    let mut truncated = false;
    let mut names = HashSet::new();
    let mut uids = HashSet::new();
    for (pod, _) in &pods {
        let name = pod
            .metadata
            .name
            .as_deref()
            .filter(|name| dns_subdomain(name))
            .ok_or(ResourceListError::InvalidResponse("pods"))?;
        let uid = pod
            .metadata
            .uid
            .as_deref()
            .filter(|uid| valid_resource_uid(uid))
            .ok_or(ResourceListError::InvalidResponse("pods"))?;
        if !names.insert(name) || !uids.insert(uid) {
            return Err(ResourceListError::InvalidResponse("pods").into());
        }
        let mut containers: Vec<_> = container_names(pod).collect();
        containers.sort_unstable();
        let mut previous = None;
        for container in containers {
            if container.len() > 63 || !dns_label(container) || previous == Some(container) {
                return Err(ResourceListError::InvalidResponse("pods").into());
            }
            previous = Some(container);
            if sources.len() < MAX_AVAILABLE_SOURCES {
                sources.push(DeploymentLogSource {
                    pod: name.into(),
                    pod_uid: uid.into(),
                    container: container.into(),
                });
            } else {
                truncated = true;
            }
        }
    }
    Ok(DeploymentLogSources {
        client: client.clone(),
        deployment: deployment.clone(),
        sources,
        truncated,
    })
}

impl DeploymentLogSources {
    pub fn deployment(&self) -> &DeploymentSelection {
        &self.deployment
    }

    pub fn sources(&self) -> &[DeploymentLogSource] {
        &self.sources
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub async fn snapshot(
        &self,
        selected: &[DeploymentLogSource],
    ) -> Result<Vec<DeploymentLogSnapshot>, DeploymentLogsError> {
        let current = self.verify_selection(selected).await?;
        let mut tasks = JoinSet::new();
        for (index, (source, current)) in selected.iter().cloned().zip(current).enumerate() {
            let client = self.client.clone();
            tasks.spawn(async move {
                let snapshot = if current {
                    snapshot_source(&client, source).await
                } else {
                    DeploymentLogSnapshot {
                        source,
                        lines: Vec::new(),
                        error: Some(DeploymentLogSourceError::SourceChanged),
                    }
                };
                (index, snapshot)
            });
        }
        let mut results = Vec::with_capacity(selected.len());
        while let Some(result) = tasks.join_next().await {
            results.push(result.map_err(|_| DeploymentLogsError::TaskInterrupted)?);
        }
        results.sort_unstable_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, snapshot)| snapshot).collect())
    }

    pub async fn follow(
        &self,
        selected: &[DeploymentLogSource],
        output: mpsc::Sender<DeploymentLogUpdate>,
    ) -> Result<(), DeploymentLogsError> {
        tokio::select! {
            biased;
            () = output.closed() => Ok(()),
            result = async {
                let current = self.verify_selection(selected).await?;
                let mut tasks = JoinSet::new();
                for (index, (source, current)) in selected.iter().cloned().zip(current).enumerate() {
                    let client = self.client.clone();
                    let output = output.clone();
                    tasks.spawn(async move {
                        let error = if current {
                            follow_source(&client, source, index, &output).await.err().map(Into::into)
                        } else {
                            Some(DeploymentLogSourceError::SourceChanged)
                        };
                        let _ = output.send(DeploymentLogUpdate::Finished { source: index, error }).await;
                    });
                }
                while let Some(result) = tasks.join_next().await {
                    result.map_err(|_| DeploymentLogsError::TaskInterrupted)?;
                }
                Ok(())
            } => result,
        }
    }

    async fn verify_selection(
        &self,
        selected: &[DeploymentLogSource],
    ) -> Result<Vec<bool>, DeploymentLogsError> {
        if selected.is_empty()
            || selected.len() > MAX_SELECTED_SOURCES
            || selected.iter().collect::<HashSet<_>>().len() != selected.len()
            || selected.iter().any(|source| !self.sources.contains(source))
        {
            return Err(DeploymentLogsError::InvalidSources);
        }

        let pods = verified_pods(&self.client, &self.deployment).await?;
        Ok(selected
            .iter()
            .map(|source| {
                pods.iter().any(|(pod, _)| {
                    pod.metadata.name.as_deref() == Some(&source.pod)
                        && pod.metadata.uid.as_deref() == Some(&source.pod_uid)
                        && container_names(pod).any(|container| container == source.container)
                })
            })
            .collect())
    }
}

async fn verified_pods(
    client: &Client,
    deployment: &DeploymentSelection,
) -> Result<Vec<(Pod, String)>, DeploymentLogsError> {
    read_deployment(client, &deployment.name, Some(&deployment.uid)).await?;
    Ok(owned_pods(
        client,
        &deployment.namespace,
        &deployment.name,
        &deployment.uid,
    )
    .await?)
}

fn container_names(pod: &Pod) -> impl Iterator<Item = &str> {
    pod.spec.iter().flat_map(|spec| {
        spec.containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .map(|container| container.name.as_str())
    })
}

async fn snapshot_source(client: &Client, source: DeploymentLogSource) -> DeploymentLogSnapshot {
    let mut lines = Vec::new();
    let result = async {
        let (sender, mut receiver) = mpsc::channel(16);
        let read = tokio::time::timeout(
            SNAPSHOT_TIMEOUT,
            stream_current_snapshot(
                client,
                &source.pod,
                source.container.clone(),
                source.pod_uid.clone(),
                MAX_LOG_BYTES,
                sender,
            ),
        );
        let collect = async {
            while let Some(line) = receiver.recv().await {
                if lines.len() == TAIL_LINES as usize {
                    receiver.close();
                    return Err(PodLogError::SnapshotTooLarge);
                }
                lines.push(line);
            }
            Ok(())
        };
        let (read, collect) = tokio::join!(read, collect);
        collect?;
        read.map_err(|_| DeploymentLogSourceError::Timeout)??;
        Ok(())
    }
    .await;
    DeploymentLogSnapshot {
        source,
        lines,
        error: result.err(),
    }
}

async fn follow_source(
    client: &Client,
    source: DeploymentLogSource,
    index: usize,
    output: &mpsc::Sender<DeploymentLogUpdate>,
) -> Result<(), PodLogError> {
    let options = PodLogOptions {
        container: source.container,
        previous: false,
        follow: true,
        expected_uid: Some(source.pod_uid),
    };
    let (lines, mut receive) = mpsc::channel(16);
    let forward = async {
        while let Some(text) = receive.recv().await {
            if output
                .send(DeploymentLogUpdate::Line {
                    source: index,
                    text,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    };
    let (result, ()) = tokio::join!(
        stream_with_client(client, &source.pod, options, lines),
        forward
    );
    result
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        future,
        pin::Pin,
        task::{Context, Poll},
    };

    use http::{Method, Request, Response, StatusCode};
    use http_body_util::{Either, channel::Channel};
    use hyper::body::{Body as HttpBody, Bytes, Frame};
    use kube::client::Body;
    use serde_json::{Value, json};
    use tokio::sync::oneshot;
    use tower::service_fn;

    use super::*;

    const DEPLOYMENT: &str = "/apis/apps/v1/namespaces/team/deployments/web";
    const SETS: &str = "/apis/apps/v1/namespaces/team/replicasets";
    const PODS: &str = "/api/v1/namespaces/team/pods";

    type Step = (String, StatusCode, String);

    struct LiveFixtureBody {
        inner: Channel<Bytes>,
        _dropped: oneshot::Sender<()>,
    }

    impl HttpBody for LiveFixtureBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
            Pin::new(&mut self.inner).poll_frame(cx)
        }
    }

    fn fixture(steps: Vec<Step>) -> Client {
        fixture_with_live(steps, None)
    }

    fn fixture_with_live(
        mut steps: Vec<Step>,
        mut live: Option<(&'static str, LiveFixtureBody)>,
    ) -> Client {
        let follow = live.is_some();
        Client::new(
            service_fn(move |request: Request<Body>| {
                assert_eq!(request.method(), Method::GET);
                let path = request.uri().path();
                let index = steps
                    .iter()
                    .position(|step| step.0 == path)
                    .unwrap_or_else(|| {
                        panic!("unexpected request: {path}");
                    });
                let (_, status, body) = steps.remove(index);
                let query = request.uri().query().unwrap_or_default();
                if path.ends_with("/log") {
                    assert!(query.contains("container=app"));
                    assert!(query.contains("tailLines=500"));
                    assert_eq!(query.contains("limitBytes=524288"), !follow);
                    assert!(query.contains("timestamps=true"));
                    assert!(!query.contains("previous="));
                    assert_eq!(query.contains("follow=true"), follow);
                } else if [PODS, SETS].contains(&path) {
                    assert_eq!(query, "&limit=500");
                } else if path.starts_with(PODS) {
                    assert!(
                        request.headers()["accept"]
                            .to_str()
                            .unwrap()
                            .contains("PartialObjectMetadata")
                    );
                }
                let body = if live
                    .as_ref()
                    .is_some_and(|(live_path, _)| path == *live_path)
                {
                    Either::Right(live.take().unwrap().1)
                } else {
                    Either::Left(Body::from(body.into_bytes()))
                };
                future::ready(Ok::<_, Infallible>(
                    Response::builder().status(status).body(body).unwrap(),
                ))
            }),
            "team",
        )
    }

    fn ok(path: &str, value: Value) -> Step {
        (path.into(), StatusCode::OK, value.to_string())
    }

    fn selection() -> DeploymentSelection {
        DeploymentSelection {
            name: "web".into(),
            namespace: "team".into(),
            uid: "dep-uid".into(),
        }
    }

    fn deployment(uid: &str) -> Step {
        ok(
            DEPLOYMENT,
            json!({"kind":"Deployment","apiVersion":"apps/v1",
            "metadata":{"name":"web","namespace":"team","uid":uid}}),
        )
    }

    fn owner(kind: &str, name: &str, uid: &str) -> Value {
        json!({"apiVersion":"apps/v1","kind":kind,"name":name,"uid":uid,"controller":true})
    }

    fn pod(name: &str, uid: &str, owner: Value) -> Value {
        json!({"metadata":{"name":name,"namespace":"team","uid":uid,"labels":{"app":"web"},
            "ownerReferences":[owner]}, "spec":{"containers":[{"name":"app"}],"initContainers":[{"name":"setup"}]}})
    }

    fn verified_inventory(pods: Vec<Value>) -> [Step; 3] {
        [
            deployment("dep-uid"),
            ok(
                SETS,
                json!({"kind":"ReplicaSetList","apiVersion":"apps/v1","items":[
                    {"metadata":{"name":"web-rs","namespace":"team","uid":"rs-uid",
                        "ownerReferences":[owner("Deployment", "web", "dep-uid")]}},
                    {"metadata":{"name":"web-old","namespace":"team","uid":"old-rs",
                        "ownerReferences":[owner("Deployment", "web", "old-dep")]}},
                ]}),
            ),
            ok(
                PODS,
                json!({"kind":"PodList","apiVersion":"v1","items":pods}),
            ),
        ]
    }

    fn owned(name: &str, uid: &str) -> Value {
        pod(name, uid, owner("ReplicaSet", "web-rs", "rs-uid"))
    }

    fn metadata(name: &str, uid: &str) -> Step {
        ok(
            &format!("{PODS}/{name}"),
            json!({"kind":"PartialObjectMetadata","apiVersion":"meta.k8s.io/v1",
            "metadata":{"name":name,"namespace":"team","uid":uid}}),
        )
    }

    fn log(name: &str, status: StatusCode, body: &str) -> Step {
        (format!("{PODS}/{name}/log"), status, body.into())
    }

    #[test]
    fn combines_by_server_instant_with_stable_source_ties_and_retains_unknown_lines() {
        let snapshot = |pod: &str, container: &str, lines: &[&str], error| DeploymentLogSnapshot {
            source: DeploymentLogSource {
                pod: pod.into(),
                pod_uid: format!("{pod}-uid"),
                container: container.into(),
            },
            lines: lines.iter().map(|line| (*line).into()).collect(),
            error,
        };
        let snapshots = [
            snapshot(
                "web-z",
                "app",
                &[
                    "2026-11-30T00:00:00.123456789Z equal from z",
                    "2026-11-30T00:00:00.123456788Z earlier by one nanosecond",
                    "plain text",
                ],
                Some(DeploymentLogSourceError::Timeout),
            ),
            snapshot(
                "web-a",
                "sidecar",
                &["2026-11-30T00:00:00.123456789Z equal from sidecar"],
                None,
            ),
            snapshot(
                "web-a",
                "app",
                &[
                    "2026-11-30T01:00:00.123456789+01:00 equal from app first",
                    "2026-11-30T00:00:00.123456789Z equal from app second",
                    "2026-11-31T00:00:00Z impossible date",
                    "2026-11-30T00:00Z shorthand",
                    "2026-11-30T00:00:00 no offset",
                    "",
                ],
                None,
            ),
            snapshot(
                "web-denied",
                "app",
                &[],
                Some(DeploymentLogSourceError::Log(PodLogError::Forbidden)),
            ),
        ];
        let combined = combined_snapshot_lines(&snapshots);
        let rows: Vec<_> = combined
            .iter()
            .map(|line| (line.source.pod.as_str(), line.text))
            .collect();
        assert_eq!(
            rows,
            [
                ("web-z", snapshots[0].lines[1].as_str()),
                ("web-a", snapshots[2].lines[0].as_str()),
                ("web-a", snapshots[2].lines[1].as_str()),
                ("web-a", snapshots[1].lines[0].as_str()),
                ("web-z", snapshots[0].lines[0].as_str()),
                ("web-a", snapshots[2].lines[2].as_str()),
                ("web-a", snapshots[2].lines[3].as_str()),
                ("web-a", snapshots[2].lines[4].as_str()),
                ("web-a", ""),
                ("web-z", "plain text"),
            ]
        );
        assert!(combined[..5].iter().all(|line| line.timestamp.is_some()));
        assert!(combined[5..].iter().all(|line| line.timestamp.is_none()));
        assert!(matches!(
            snapshots[0].error,
            Some(DeploymentLogSourceError::Timeout)
        ));
        assert!(matches!(
            snapshots[3].error,
            Some(DeploymentLogSourceError::Log(PodLogError::Forbidden))
        ));
        assert!(combined_snapshot_lines(&[]).is_empty());
    }

    #[tokio::test]
    async fn live_follow_keeps_healthy_sources_and_closes_the_body_when_the_reader_leaves() {
        let selected_pods = vec![
            owned("denied", "denied-uid"),
            owned("good", "good-uid"),
            owned("moved", "moved-uid"),
            owned("replaced", "old-uid"),
        ];
        let fresh_pods = vec![
            owned("denied", "denied-uid"),
            owned("good", "good-uid"),
            pod(
                "moved",
                "moved-uid",
                owner("ReplicaSet", "web-old", "old-rs"),
            ),
            owned("replaced", "old-uid"),
        ];
        let (mut send_frame, body) = Channel::new(1);
        let (dropped, wait_for_drop) = oneshot::channel();
        let client = fixture_with_live(
            verified_inventory(selected_pods)
                .into_iter()
                .chain(verified_inventory(fresh_pods))
                .chain([
                    metadata("denied", "denied-uid"),
                    log("denied", StatusCode::FORBIDDEN, "private"),
                    metadata("good", "good-uid"),
                    log("good", StatusCode::OK, ""),
                    metadata("good", "good-uid"),
                    metadata("replaced", "old-uid"),
                    log("replaced", StatusCode::OK, "foreign log text"),
                    metadata("replaced", "new-uid"),
                ])
                .collect(),
            Some((
                "/api/v1/namespaces/team/pods/good/log",
                LiveFixtureBody {
                    inner: body,
                    _dropped: dropped,
                },
            )),
        );
        let catalog = list_sources(&client, &selection()).await.unwrap();
        let selected: Vec<_> = catalog
            .sources()
            .iter()
            .filter(|source| source.container == "app")
            .cloned()
            .collect();
        let (output, mut events) = mpsc::channel(1);
        let follow = tokio::spawn(async move { catalog.follow(&selected, output).await });

        send_frame
            .send_data(Bytes::from_static(b"2026-11-30T00:00:02Z first\n"))
            .await
            .unwrap();
        let mut received = [false; 4];
        tokio::time::timeout(Duration::from_secs(1), async {
            for _ in 0..4 {
                let index = match events.recv().await.unwrap() {
                    DeploymentLogUpdate::Finished {
                        source: 0,
                        error: Some(DeploymentLogSourceError::Log(PodLogError::Forbidden)),
                    } => 0,
                    DeploymentLogUpdate::Line { source: 1, text } => {
                        assert_eq!(text, "2026-11-30T00:00:02Z first");
                        1
                    }
                    DeploymentLogUpdate::Finished {
                        source: 2,
                        error: Some(DeploymentLogSourceError::SourceChanged),
                    } => 2,
                    DeploymentLogUpdate::Finished {
                        source: 3,
                        error: Some(DeploymentLogSourceError::Log(PodLogError::PodChanged)),
                    } => 3,
                    _ => panic!("unexpected follow update"),
                };
                assert!(!received[index]);
                received[index] = true;
            }
        })
        .await
        .unwrap();
        assert!(received.into_iter().all(|seen| seen));

        send_frame
            .send_data(Bytes::from_static(b"2026-11-30T00:00:01Z next arrival\n"))
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap();
        assert!(
            matches!(next, Some(DeploymentLogUpdate::Line { source: 1, text }) if text == "2026-11-30T00:00:01Z next arrival")
        );
        drop(events);
        tokio::time::timeout(Duration::from_secs(1), follow)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), wait_for_drop)
                .await
                .unwrap()
                .is_err()
        );
    }

    #[tokio::test]
    async fn live_follow_rejects_a_replaced_deployment_before_opening_any_stream() {
        let client = fixture(
            verified_inventory(vec![owned("old", "old-uid")])
                .into_iter()
                .chain([deployment("replaced")])
                .collect(),
        );
        let catalog = list_sources(&client, &selection()).await.unwrap();
        let (output, mut events) = mpsc::channel(1);
        assert!(matches!(
            catalog.follow(&catalog.sources()[..1], output).await,
            Err(DeploymentLogsError::Deployment(
                DeploymentDetailsError::InvalidIdentity
            ))
        ));
        assert!(events.recv().await.is_none());
    }

    #[tokio::test]
    async fn reads_only_selected_owned_current_logs_and_keeps_source_failures_separate() {
        let mut foreign_owner = owner("ReplicaSet", "web-rs", "rs-uid");
        foreign_owner["apiVersion"] = json!("other/v1");
        let inventory = verified_inventory(vec![
            owned("good", "good-uid"),
            owned("denied", "denied-uid"),
            owned("replaced", "old-pod-uid"),
            owned("moved", "moved-uid"),
            pod(
                "stale-deployment",
                "a",
                owner("ReplicaSet", "web-old", "old-rs"),
            ),
            pod("stale-set", "b", owner("ReplicaSet", "web-rs", "old-rs")),
            pod("wrong-version", "c", foreign_owner),
        ]);
        let refresh = verified_inventory(vec![
            owned("good", "good-uid"),
            owned("denied", "denied-uid"),
            owned("replaced", "old-pod-uid"),
            pod(
                "moved",
                "moved-uid",
                owner("ReplicaSet", "web-rs", "old-rs"),
            ),
        ]);
        let client = fixture(
            inventory
                .into_iter()
                .chain(refresh)
                .chain([
                    metadata("good", "good-uid"),
                    log("good", StatusCode::OK, "2026-11-30T00:00:00Z fixture\n"),
                    metadata("good", "good-uid"),
                    metadata("denied", "denied-uid"),
                    log("denied", StatusCode::FORBIDDEN, "private error body"),
                    metadata("replaced", "old-pod-uid"),
                    log("replaced", StatusCode::OK, "replacement line"),
                    metadata("replaced", "new-pod-uid"),
                ])
                .collect(),
        );
        let catalog = list_sources(&client, &selection()).await.unwrap();
        assert!(!catalog.truncated());
        assert_eq!(catalog.sources().len(), 8);
        assert_eq!(catalog.sources()[0].pod, "denied");
        assert_eq!(catalog.sources()[1].container, "setup");
        let selected: Vec<_> = catalog
            .sources()
            .iter()
            .filter(|item| item.container == "app")
            .cloned()
            .collect();
        let forged = DeploymentLogSource {
            pod_uid: "forged".into(),
            ..selected[0].clone()
        };
        for invalid in [
            vec![],
            vec![forged],
            vec![selected[0].clone(); 2],
            vec![selected[0].clone(); MAX_SELECTED_SOURCES + 1],
        ] {
            assert!(matches!(
                catalog.snapshot(&invalid).await,
                Err(DeploymentLogsError::InvalidSources)
            ));
        }

        let results = catalog.snapshot(&selected).await.unwrap();
        let mut results = results.into_iter();
        let denied = results.next().unwrap();
        assert_eq!(denied.source.pod, "denied");
        assert!(denied.lines.is_empty());
        assert!(matches!(
            denied.error,
            Some(DeploymentLogSourceError::Log(PodLogError::Forbidden))
        ));
        let good = results.next().unwrap();
        assert_eq!(good.source, selected[1]);
        assert_eq!(good.lines, ["2026-11-30T00:00:00Z fixture"]);
        assert!(good.error.is_none());
        let moved = results.next().unwrap();
        assert!(matches!(
            moved.error,
            Some(DeploymentLogSourceError::SourceChanged)
        ));
        let replaced = results.next().unwrap();
        assert!(replaced.lines.is_empty());
        assert!(matches!(
            replaced.error,
            Some(DeploymentLogSourceError::Log(PodLogError::PodChanged))
        ));
        assert!(results.next().is_none());
    }

    #[tokio::test]
    async fn rejects_wrong_scope_replaced_deployments_and_incomplete_lists() {
        let foreign = DeploymentSelection {
            namespace: "other".into(),
            ..selection()
        };
        assert!(matches!(
            list_sources(&fixture(vec![]), &foreign).await,
            Err(DeploymentLogsError::Deployment(
                DeploymentDetailsError::InvalidSelection
            ))
        ));
        let replaced = fixture(vec![deployment("replacement")]);
        assert!(matches!(
            list_sources(&replaced, &selection()).await,
            Err(DeploymentLogsError::Deployment(
                DeploymentDetailsError::InvalidIdentity
            ))
        ));

        let [dep, sets, _] = verified_inventory(vec![]);
        let incomplete = ok(
            PODS,
            json!({"apiVersion":"v1","kind":"PodList","metadata":{"remainingItemCount":1},"items":[]}),
        );
        let client = fixture(vec![dep, sets, incomplete]);
        assert!(matches!(
            list_sources(&client, &selection()).await,
            Err(DeploymentLogsError::Inventory(
                ResourceListError::SnapshotTooLarge("pods")
            ))
        ));
    }

    #[tokio::test]
    async fn caps_inventory_and_response_bytes_and_lines() {
        let pods = (0..MAX_AVAILABLE_SOURCES)
            .rev()
            .map(|i| owned(&format!("web-{i:03}"), &format!("uid-{i}")))
            .collect();
        let client = fixture(verified_inventory(pods).into());
        let catalog = list_sources(&client, &selection()).await.unwrap();
        assert!(catalog.truncated());
        assert_eq!(catalog.sources().len(), MAX_AVAILABLE_SOURCES);
        assert_eq!(catalog.sources().last().unwrap().pod, "web-063");

        for (body, lines) in [
            ("x".repeat(MAX_LOG_BYTES + 1), 0),
            ("x\n".repeat(TAIL_LINES as usize + 1), TAIL_LINES as usize),
        ] {
            let source = catalog.sources()[0].clone();
            let client = fixture(vec![
                metadata(&source.pod, &source.pod_uid),
                log(&source.pod, StatusCode::OK, &body),
                metadata(&source.pod, &source.pod_uid),
            ]);
            let result = snapshot_source(&client, source).await;
            assert_eq!(result.lines.len(), lines);
            assert!(matches!(
                result.error,
                Some(DeploymentLogSourceError::Log(PodLogError::SnapshotTooLarge))
            ));
        }
    }
}
