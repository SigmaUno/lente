use std::{collections::HashSet, sync::Arc};

use kube::{Client, Config};

use crate::{
    pod_eviction::{PodEvictionError, PodEvictor},
    resources::client,
};

use super::{BlockedDrainPod, DrainPod, DrainPreview, NodeDrainError, block_reasons, preview};

#[derive(Clone)]
pub struct NodeDrainer {
    client: Arc<Client>,
}

pub struct DrainReview {
    client: Arc<Client>,
    plan: DrainPreview,
}

impl DrainReview {
    pub fn plan(&self) -> &DrainPreview {
        &self.plan
    }
}

#[derive(Debug)]
pub struct DrainOutcome {
    pub node_name: String,
    pub node_uid: String,
    pub accepted: Vec<DrainPod>,
    pub remaining: Vec<DrainPod>,
    pub reviewed_blocked: Vec<BlockedDrainPod>,
    pub stop: Option<DrainStop>,
}

#[derive(Debug)]
pub enum DrainStop {
    Plan(NodeDrainError),
    Pod {
        pod: DrainPod,
        error: PodEvictionError,
    },
}

impl NodeDrainer {
    pub fn new(config: Config) -> Result<Self, NodeDrainError> {
        Ok(Self::from_client(client(config)?))
    }

    pub(crate) fn from_client(client: Client) -> Self {
        Self {
            client: Arc::new(client),
        }
    }

    pub async fn review(&self, name: &str, uid: &str) -> Result<DrainReview, NodeDrainError> {
        let plan = preview(&self.client, name, uid).await?;
        if !plan.unschedulable {
            return Err(NodeDrainError::NodeNotCordoned);
        }
        Ok(DrainReview {
            client: self.client.clone(),
            plan,
        })
    }

    pub async fn apply(&self, review: DrainReview) -> Result<DrainOutcome, NodeDrainError> {
        if !Arc::ptr_eq(&self.client, &review.client) {
            return Err(NodeDrainError::ScopeMismatch);
        }
        let mut outcome = DrainOutcome {
            node_name: review.plan.node_name,
            node_uid: review.plan.node_uid,
            accepted: Vec::new(),
            remaining: review.plan.eligible,
            reviewed_blocked: review.plan.blocked,
            stop: None,
        };
        if let Err(error) = self.check_plan(&outcome).await {
            outcome.stop = Some(DrainStop::Plan(error));
            return Ok(outcome);
        }
        let evictor = PodEvictor::from_shared_client(self.client.clone());
        while let Some(pod) = outcome.remaining.first() {
            match self.evict_reviewed_pod(&evictor, &outcome, pod).await {
                Ok(()) => outcome.accepted.push(outcome.remaining.remove(0)),
                Err(stop) => {
                    outcome.stop = Some(stop);
                    break;
                }
            }
        }
        Ok(outcome)
    }

    async fn check_plan(&self, outcome: &DrainOutcome) -> Result<(), NodeDrainError> {
        let fresh = preview(&self.client, &outcome.node_name, &outcome.node_uid).await?;
        if !fresh.unschedulable {
            return Err(NodeDrainError::NodeNotCordoned);
        }
        let accepted: HashSet<_> = outcome.accepted.iter().collect();
        // Accepted Pods can disappear or remain visible while terminating.
        if !fresh
            .eligible
            .iter()
            .filter(|pod| !accepted.contains(pod))
            .eq(&outcome.remaining)
            || !fresh
                .blocked
                .iter()
                .filter(|row| !accepted.contains(&row.pod))
                .eq(&outcome.reviewed_blocked)
        {
            return Err(NodeDrainError::PlanChanged);
        }
        Ok(())
    }

    async fn evict_reviewed_pod(
        &self,
        evictor: &PodEvictor,
        outcome: &DrainOutcome,
        target: &DrainPod,
    ) -> Result<(), DrainStop> {
        let stopped = |error| DrainStop::Pod {
            pod: target.clone(),
            error,
        };
        let review = evictor
            .preview_for_drain(&target.namespace, &target.name, &target.uid, |pod| {
                if pod.spec.as_ref().and_then(|spec| spec.node_name.as_deref())
                    != Some(outcome.node_name.as_str())
                    || !block_reasons(pod, &target.namespace).is_empty()
                {
                    return Err(PodEvictionError::Conflict);
                }
                Ok(())
            })
            .await
            .map_err(stopped)?;
        self.check_plan(outcome).await.map_err(DrainStop::Plan)?;
        evictor.apply(review).await.map_err(stopped)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible};

    use http::{Method, Response, StatusCode};
    use http_body_util::BodyExt;
    use kube::client::Body;
    use serde_json::{Value, json};
    use tower::service_fn;

    use super::*;

    const NODE: &str = "worker.example";
    const UID: &str = "node-uid";

    enum Step {
        Node(&'static str, bool),
        List(Vec<Value>),
        Pod(&'static str, &'static str, Value),
        Evict(&'static str, &'static str, bool, StatusCode, Value),
    }

    fn fixture(steps: impl IntoIterator<Item = Step>) -> NodeDrainer {
        let mut steps = VecDeque::from_iter(steps);
        NodeDrainer::from_client(Client::new(
            service_fn(move |request: http::Request<Body>| {
                let step = steps.pop_front().expect("unexpected request");
                async move {
                    let (status, reply) = match step {
                        Step::Node(uid, cordoned) => {
                            assert_eq!(request.method(), Method::GET);
                            assert_eq!(request.uri().path(), "/api/v1/nodes/worker.example");
                            assert_eq!(request.uri().query(), None);
                            (
                                StatusCode::OK,
                                json!({
                                    "apiVersion":"v1", "kind":"Node", "metadata":{"name":NODE,"uid":uid},
                                    "spec":{"unschedulable":cordoned}
                                }),
                            )
                        }
                        Step::List(pods) => {
                            assert_eq!(request.method(), Method::GET);
                            assert_eq!(request.uri().path(), "/api/v1/pods");
                            let query = request.uri().query().unwrap();
                            assert!(query.contains("fieldSelector=spec.nodeName%3Dworker.example"));
                            assert!(query.contains("limit=500"));
                            (
                                StatusCode::OK,
                                json!({"apiVersion":"v1","kind":"PodList","items":pods}),
                            )
                        }
                        Step::Pod(ns, name, body) => {
                            assert_eq!(request.method(), Method::GET);
                            assert_eq!(
                                request.uri().path(),
                                format!("/api/v1/namespaces/{ns}/pods/{name}")
                            );
                            assert_eq!(request.uri().query(), None);
                            (StatusCode::OK, body)
                        }
                        Step::Evict(ns, name, dry_run, status, body) => {
                            assert_eq!(request.method(), Method::POST);
                            assert_eq!(
                                request.uri().path(),
                                format!("/api/v1/namespaces/{ns}/pods/{name}/eviction")
                            );
                            assert_eq!(request.uri().query(), dry_run.then_some("dryRun=All"));
                            let bytes = request.into_body().collect().await.unwrap().to_bytes();
                            let actual: Value = serde_json::from_slice(&bytes).unwrap();
                            let mut expected = json!({
                                "apiVersion":"policy/v1","kind":"Eviction",
                                "metadata":{"name":name,"namespace":ns},
                                "deleteOptions":{"preconditions":{"uid":format!("{name}-uid"),"resourceVersion":"17"}}
                            });
                            if dry_run {
                                expected["deleteOptions"]["dryRun"] = json!(["All"]);
                            }
                            assert_eq!(actual, expected);
                            (status, body)
                        }
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(reply.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            }),
            "default",
        ))
    }

    fn pod(ns: &str, name: &str) -> Value {
        json!({
            "apiVersion":"v1","kind":"Pod",
            "metadata":{"name":name,"namespace":ns,"uid":format!("{name}-uid"),"resourceVersion":"17",
                "ownerReferences":[{"apiVersion":"apps/v1","kind":"ReplicaSet","name":"owner","uid":"owner-uid","controller":true}]},
            "spec":{"nodeName":NODE,"containers":[]}
        })
    }

    fn plan(pods: Vec<Value>) -> [Step; 3] {
        [
            Step::Node(UID, true),
            Step::List(pods),
            Step::Node(UID, true),
        ]
    }

    fn accepted(ns: &'static str, name: &'static str, dry_run: bool) -> Step {
        Step::Evict(
            ns,
            name,
            dry_run,
            StatusCode::OK,
            json!({"apiVersion":"v1","kind":"Status","status":"Success"}),
        )
    }

    #[tokio::test]
    async fn evicts_only_reviewed_eligible_pods_with_preconditions_and_reports_blocked_residents() {
        let a = pod("team-a", "first");
        let b = pod("team-b", "second");
        let blocked = pod("kube-system", "system");
        let pods = vec![a.clone(), b.clone(), blocked.clone()];
        let mut terminating = a.clone();
        terminating["metadata"]["deletionTimestamp"] = json!("2026-01-02T03:00:00Z");
        let steps = plan(pods.clone())
            .into_iter()
            .chain(plan(pods.clone()))
            .chain([
                Step::Pod("team-a", "first", a),
                accepted("team-a", "first", true),
            ])
            .chain(plan(pods))
            .chain([
                accepted("team-a", "first", false),
                Step::Pod("team-b", "second", b.clone()),
                accepted("team-b", "second", true),
            ])
            .chain(plan(vec![terminating, b, blocked]))
            .chain([accepted("team-b", "second", false)]);
        let drainer = fixture(steps);
        let review = drainer.review(NODE, UID).await.unwrap();
        let eligible = review.plan().eligible.clone();
        let blocked = review.plan().blocked.clone();
        let outcome = drainer.apply(review).await.unwrap();
        assert_eq!(outcome.accepted, eligible);
        assert!(outcome.remaining.is_empty());
        assert_eq!(outcome.reviewed_blocked, blocked);
        assert_eq!(outcome.reviewed_blocked[0].pod.name, "system");
        assert!(outcome.stop.is_none());
    }

    #[tokio::test]
    async fn stops_with_partial_results_on_denial_conflict_or_uncertainty() {
        for (status, body, error) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                json!({"apiVersion":"v1","kind":"Status",
                "details":{"causes":[{"reason":"DisruptionBudget"}]}}),
                "pdb",
            ),
            (StatusCode::FORBIDDEN, json!({}), "forbidden"),
            (StatusCode::CONFLICT, json!({}), "conflict"),
            (StatusCode::OK, json!({}), "uncertain"),
        ] {
            let a = pod("team", "first");
            let b = pod("team", "second");
            let c = pod("team", "third");
            let pods = vec![a.clone(), b.clone(), c.clone()];
            let steps = plan(pods.clone())
                .into_iter()
                .chain(plan(pods.clone()))
                .chain([
                    Step::Pod("team", "first", a),
                    accepted("team", "first", true),
                ])
                .chain(plan(pods))
                .chain([
                    accepted("team", "first", false),
                    Step::Pod("team", "second", b.clone()),
                    accepted("team", "second", true),
                ])
                .chain(plan(vec![b, c]))
                .chain([Step::Evict("team", "second", false, status, body)]);
            let drainer = fixture(steps);
            let review = drainer.review(NODE, UID).await.unwrap();
            let outcome = drainer.apply(review).await.unwrap();
            assert_eq!(outcome.accepted[0].name, "first");
            assert_eq!(
                outcome
                    .remaining
                    .iter()
                    .map(|pod| pod.name.as_str())
                    .collect::<Vec<_>>(),
                ["second", "third"]
            );
            let Some(DrainStop::Pod { pod, error: actual }) = outcome.stop else {
                panic!("expected Pod stop");
            };
            assert_eq!(pod.name, "second");
            assert!(matches!(
                (error, actual),
                ("pdb", PodEvictionError::DisruptionBudget)
                    | ("forbidden", PodEvictionError::EvictionForbidden)
                    | ("conflict", PodEvictionError::Conflict)
                    | ("uncertain", PodEvictionError::ApplyUnconfirmed)
            ));
        }
    }

    #[tokio::test]
    async fn rejects_changed_plans_and_node_identity_before_evictions() {
        let drainer = fixture([
            Step::Node(UID, false),
            Step::List(vec![]),
            Step::Node(UID, false),
        ]);
        assert!(matches!(
            drainer.review(NODE, UID).await,
            Err(NodeDrainError::NodeNotCordoned)
        ));

        for changed in [
            vec![Step::Node("replacement", true)],
            vec![
                Step::Node(UID, false),
                Step::List(vec![]),
                Step::Node(UID, false),
            ],
            Vec::from(plan(vec![pod("team", "new-pod")])),
        ] {
            let drainer = fixture(
                plan(vec![pod("team", "reviewed")])
                    .into_iter()
                    .chain(changed),
            );
            let review = drainer.review(NODE, UID).await.unwrap();
            let outcome = drainer.apply(review).await.unwrap();
            assert!(outcome.accepted.is_empty());
            assert_eq!(outcome.remaining[0].name, "reviewed");
            assert!(matches!(
                outcome.stop,
                Some(DrainStop::Plan(
                    NodeDrainError::NodeReplaced
                        | NodeDrainError::NodeNotCordoned
                        | NodeDrainError::PlanChanged
                ))
            ));
        }
    }

    #[tokio::test]
    async fn verifies_target_after_review_and_checks_scope() {
        let a = pod("team", "first");
        let mut moved = a.clone();
        moved["spec"]["nodeName"] = json!("another-worker");
        let drainer = fixture(
            plan(vec![a.clone()])
                .into_iter()
                .chain(plan(vec![a]))
                .chain([Step::Pod("team", "first", moved)]),
        );
        let review = drainer.review(NODE, UID).await.unwrap();
        let outcome = drainer.apply(review).await.unwrap();
        assert!(matches!(
            outcome.stop,
            Some(DrainStop::Pod {
                error: PodEvictionError::Conflict,
                ..
            })
        ));

        let drainer = fixture(plan(vec![]));
        let review = drainer.review(NODE, UID).await.unwrap();
        assert!(matches!(
            fixture([]).apply(review).await,
            Err(NodeDrainError::ScopeMismatch)
        ));
    }

    #[tokio::test]
    async fn changes_after_pod_dry_run_stop_before_the_eviction() {
        let a = pod("team", "first");
        let drainer = fixture(
            plan(vec![a.clone()])
                .into_iter()
                .chain(plan(vec![a.clone()]))
                .chain([
                    Step::Pod("team", "first", a.clone()),
                    accepted("team", "first", true),
                ])
                .chain(plan(vec![a, pod("team", "new")])),
        );
        let review = drainer.review(NODE, UID).await.unwrap();
        let outcome = drainer.apply(review).await.unwrap();
        assert!(outcome.accepted.is_empty());
        assert_eq!(outcome.remaining[0].name, "first");
        assert!(matches!(
            outcome.stop,
            Some(DrainStop::Plan(NodeDrainError::PlanChanged))
        ));
    }
}
