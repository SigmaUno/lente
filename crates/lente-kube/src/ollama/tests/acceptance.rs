use crate::pod_details::{
    describe_with_client,
    tests::{POD, event, fixture},
};
use serde_json::Value;

use super::*;

struct Scenario {
    name: &'static str,
    phase: &'static str,
    waiting_reason: Option<&'static str>,
    false_condition: &'static str,
    event: Option<(&'static str, &'static str, &'static str)>,
    diagnosis: &'static str,
    follow_up: &'static str,
}

#[tokio::test]
async fn accepts_scoped_pod_explanations_offline() {
    // These scripted answers are a contract fixture and a reference for separate model evaluation.
    for scenario in [
        Scenario {
            name: "crash loop",
            phase: "Running",
            waiting_reason: Some("CrashLoopBackOff"),
            false_condition: "Ready",
            event: Some(("crash-loop-event", "BackOff", "event-46488aaba9aee100")),
            diagnosis: "The container keeps restarting and Kubernetes is backing off.",
            follow_up: "Review the last termination and previous container logs.",
        },
        Scenario {
            name: "failed image pull",
            phase: "Pending",
            waiting_reason: Some("ImagePullBackOff"),
            false_condition: "ContainersReady",
            event: Some(("image-pull-event", "Failed", "event-c862c1b9bfc9a2d3")),
            diagnosis: "The container image could not be pulled and retries are backing off.",
            follow_up: "Check the image reference and registry access.",
        },
        Scenario {
            name: "unscheduled pod",
            phase: "Pending",
            waiting_reason: None,
            false_condition: "PodScheduled",
            event: Some((
                "scheduling-event",
                "FailedScheduling",
                "event-28dac06cc7930142",
            )),
            diagnosis: "The scheduler has not placed the Pod on a node. The exact cause is unreported.",
            follow_up: "Review scheduling constraints and available node capacity.",
        },
        Scenario {
            name: "denied event access",
            phase: "Running",
            waiting_reason: None,
            false_condition: "Ready",
            event: None,
            diagnosis: "The Pod is not ready. Event access was denied, so the cause is undetermined.",
            follow_up: "Check the Pod conditions and ask whether event read access can be granted.",
        },
    ] {
        check_scenario(scenario).await;
    }
}

async fn check_scenario(scenario: Scenario) {
    let mut pod: Value = serde_json::from_str(POD).unwrap();
    pod["metadata"]["annotations"] = json!({"fixture/private": "fixture-private-annotation"});
    pod["spec"]["containers"][0]["image"] = json!("fixture-private-image");
    pod["status"] = json!({
        "phase": scenario.phase,
        "conditions": [{
            "type": scenario.false_condition, "status": "False", "message": "fixture-private-condition"
        }]
    });
    if let Some(reason) = scenario.waiting_reason {
        pod["status"]["containerStatuses"] = json!([{
            "name": "app", "image": "fixture-private-image", "imageID": "",
            "ready": false, "restartCount": 2,
            "state": {"waiting": {"reason": reason, "message": "fixture-private-status"}}
        }]);
    }

    let mut cited_ids = vec!["pod-status", "condition-1"];
    let (status, events, expected_events) = match scenario.event {
        Some((event_uid, reason, id)) => {
            cited_ids.push(id);
            let scoped_event = |uid: &str, namespace: &str, event_uid: &str| {
                let mut item = event(uid, namespace, reason, "2026-11-30T09:02:00Z");
                item["metadata"]["uid"] = json!(event_uid);
                item["message"] = json!("fixture-private-event-message");
                item
            };
            let events = json!({"items":[
                scoped_event("old-uid", "team", "replaced-pod-event"),
                scoped_event("current-uid", "other", "wrong-namespace-event"),
                scoped_event("current-uid", "team", event_uid),
            ]});
            (
                StatusCode::OK,
                events.to_string(),
                json!({
                    "entries": [{
                        "id": id, "reason": reason, "type": "Warning",
                        "last_observed": "2026-11-30T09:02:00Z", "count": null, "count_is_lower_bound": false
                    }],
                    "truncated": false
                }),
            )
        }
        None => (
            StatusCode::FORBIDDEN,
            "fixture-private-denial".into(),
            json!({"state":"denied"}),
        ),
    };
    let kube = fixture([
        (StatusCode::OK, serde_json::to_vec(&pod).unwrap()),
        (status, events.into_bytes()),
    ]);
    let pod = describe_with_client(&kube, "example.pod").await.unwrap();
    let snapshot =
        PodEvidenceSnapshot::new(&pod.namespace, &pod.name, &pod.uid, &pod.evidence).unwrap();

    let (client, mut server) = duplex(4096);
    let (progress, updates) = watch::channel(0);
    let request = chat_request(endpoint(), MODEL, &snapshot).unwrap();
    let fake_ollama = async {
        let body: Value = serde_json::from_slice(&read_request(&mut server).await).unwrap();
        let submitted = body["messages"][1]["content"].as_str().unwrap();
        assert_eq!(submitted, snapshot.as_json(), "{}", scenario.name);
        assert!(!submitted.contains("fixture-private"), "{}", scenario.name);
        let evidence: Value = serde_json::from_str(submitted).unwrap();
        assert_eq!(
            evidence["pod"],
            json!({"name":"example.pod", "namespace":"team", "uid":"current-uid"})
        );
        assert_eq!(
            evidence["status"],
            json!({
                "id":"pod-status", "phase":scenario.phase, "reason":scenario.waiting_reason
            })
        );
        assert_eq!(
            evidence["conditions"],
            json!([{
                "id":"condition-1", "type":scenario.false_condition, "status":"False", "last_transition":null
            }])
        );
        assert_eq!(evidence["events"], expected_events, "{}", scenario.name);
        let mut allowed_ids = cited_ids.clone();
        allowed_ids.sort_unstable();
        assert_eq!(
            body["format"]["properties"]["evidence_ids"]["items"]["enum"],
            json!(allowed_ids)
        );

        let answer = json!({
            "diagnosis":scenario.diagnosis, "evidence_ids":cited_ids, "follow_up_checks":[scenario.follow_up]
        }).to_string();
        let (first, last) = answer.split_at(answer.find(',').unwrap() + 1);
        let frames = frame(first, false) + &frame(last, true);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {NDJSON}\r\nContent-Length: {}\r\n\r\n",
            frames.len()
        );
        server.write_all(head.as_bytes()).await.unwrap();
        server.write_all(frames.as_bytes()).await.unwrap();
    };
    let (advice, ()) = tokio::join!(
        with_limits(
            &progress,
            Duration::from_secs(5),
            exchange_on(client, request, &snapshot, &progress)
        ),
        fake_ollama,
    );
    let advice = advice.unwrap_or_else(|error| panic!("{}: {error}", scenario.name));
    assert_eq!(advice.diagnosis, scenario.diagnosis);
    assert_eq!(advice.evidence_ids, cited_ids);
    assert_eq!(advice.follow_up_checks, [scenario.follow_up]);
    assert!(*updates.borrow() > 0);
}
