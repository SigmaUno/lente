use std::{io::Write, time::Duration};

use lente_kube::{
    kubeconfig::TrustedKubeconfig,
    pods::{PodListError, PodSummary, list_pods},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

async fn snapshot(status: u16, body: &str) -> Result<Vec<PodSummary>, PodListError> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(
        file,
        r#"
apiVersion: v1
kind: Config
clusters:
- name: loopback
  cluster: {{server: "http://{}"}}
contexts:
- name: loopback
  context: {{cluster: loopback, user: fixture, namespace: from-context}}
current-context: loopback
users:
- name: fixture
  user: {{token: synthetic-token}}
"#,
        listener.local_addr().unwrap()
    )
    .unwrap();
    let trusted = TrustedKubeconfig::load(Some(file.path())).unwrap();
    let mut config = trusted.select(None, Some("test-namespace")).unwrap();
    config.proxy_url = None;

    let serve = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        assert_eq!(
            request.lines().next(),
            Some("GET /api/v1/namespaces/test-namespace/pods?&limit=500 HTTP/1.1")
        );
        assert!(
            request
                .lines()
                .any(|line| line == "authorization: Bearer synthetic-token")
        );
        let headers = format!(
            "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
    };

    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, list_pods(config))
    })
    .await
    .unwrap();
    result
}

#[tokio::test]
async fn lists_pods_in_the_selected_namespace_and_reports_safe_errors() {
    let result = snapshot(
        200,
        r#"{"apiVersion":"v1","kind":"PodList","items":[
            {"metadata":{"name":"zeta","namespace":"test-namespace"},"status":{
                "phase":"Running",
                "containerStatuses":[{"name":"app","image":"app","imageID":"","ready":true,"restartCount":2}],
                "initContainerStatuses":[{"name":"init","image":"init","imageID":"","ready":true,"restartCount":3,
                    "state":{"terminated":{"exitCode":0,"reason":"Completed"}}}]
            }},
            {"metadata":{"name":"alpha","namespace":"test-namespace"}}
        ]}"#,
    )
    .await
    .unwrap();
    assert_eq!(
        result,
        [
            PodSummary {
                name: "alpha".into(),
                namespace: "test-namespace".into(),
                status: "Unknown".into(),
                restarts: 0,
            },
            PodSummary {
                name: "zeta".into(),
                namespace: "test-namespace".into(),
                status: "Running".into(),
                restarts: 5,
            },
        ]
    );
    assert!(snapshot(200, r#"{"items":[]}"#).await.unwrap().is_empty());
    let private_body = r#"{"message":"synthetic-secret"}"#;
    for (status, expected) in [
        (401, PodListError::Unauthorized),
        (403, PodListError::Forbidden),
        (429, PodListError::RateLimited),
        (200, PodListError::InvalidResponse),
    ] {
        let err = snapshot(status, private_body).await.unwrap_err();
        let debug = format!("{err:?}");
        assert_eq!(debug, format!("{expected:?}"));
        assert!(!debug.contains("synthetic-secret"));
        assert!(!err.to_string().contains("synthetic-secret"));
    }
    assert!(matches!(
        snapshot(
            200,
            r#"{"items":[],"metadata":{"continue":"opaque-token"}}"#
        )
        .await,
        Err(PodListError::SnapshotTooLarge)
    ));
}

#[tokio::test]
async fn reports_pod_and_container_reasons_before_phase() {
    let result = snapshot(
        200,
        r#"{"items":[
            {"metadata":{"name":"crashing"},"status":{"phase":"Running","containerStatuses":[
                {"name":"starting","image":"app","imageID":"","ready":false,"restartCount":0,
                    "state":{"waiting":{"reason":"ContainerCreating"}}},
                {"name":"app","image":"app","imageID":"","ready":false,"restartCount":3,
                    "state":{"waiting":{"reason":"CrashLoopBackOff"}}}
            ]}},
            {"metadata":{"name":"pulling"},"status":{"phase":"Running","containerStatuses":[
                {"name":"app","image":"app","imageID":"","ready":false,"restartCount":0,
                    "state":{"waiting":{"reason":"ImagePullBackOff"}}}
            ]}},
            {"metadata":{"name":"evicted"},"status":{"phase":"Failed","reason":"Evicted"}}
        ]}"#,
    )
    .await
    .unwrap();
    let summaries: Vec<_> = result
        .iter()
        .map(|pod| (pod.name.as_str(), pod.status.as_str(), pod.restarts))
        .collect();
    assert_eq!(
        summaries,
        [
            ("crashing", "CrashLoopBackOff", 3),
            ("evicted", "Evicted", 0),
            ("pulling", "ImagePullBackOff", 0),
        ]
    );
}

#[tokio::test]
async fn rejects_pods_outside_the_requested_namespace() {
    assert!(matches!(
        snapshot(
            200,
            r#"{"items":[
                {"metadata":{"name":"in-scope","namespace":"test-namespace"}},
                {"metadata":{"name":"out-of-scope","namespace":"other"}}
            ]}"#
        )
        .await,
        Err(PodListError::InvalidResponse)
    ));
}
