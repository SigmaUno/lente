use std::{future::Future, time::Duration};

use http_body_util::BodyExt;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Client, Config,
    api::{GetParams, LogParams, Request, Resource},
};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::kubeconfig::{ExecTrustError, credential_refresh_error, has_credential_command};

use crate::resources::{ResourceListError, request_json, valid_resource_uid};

pub(crate) const TAIL_LINES: i64 = 500;
const MAX_LINE_BYTES: usize = 16 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodLogOptions {
    pub container: String,
    pub previous: bool,
    pub follow: bool,
    pub expected_uid: Option<String>,
}

#[derive(Debug, Error)]
pub enum PodLogError {
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error("Select a pod with a valid Kubernetes name.")]
    InvalidPod,
    #[error("Select a container with a valid Kubernetes name.")]
    InvalidContainer,
    #[error("The pod changed or no longer exists. Reopen its details before loading logs.")]
    PodChanged,
    #[error("Could not verify the selected pod before reading its logs.")]
    PodVerification,
    #[error("Previous container logs cannot be followed.")]
    PreviousFollow,
    #[error(
        "This context requires a credential command. Select a context with static credentials."
    )]
    CredentialCommandRequiresApproval,
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
    #[error("The configured proxy is unsupported. Check the proxy settings for this context.")]
    UnsupportedProxy,
    #[error("Could not configure the Kubernetes client. Check the server URL and TLS settings.")]
    ClientSetup,
    #[error("Opening the pod log stream timed out. Check cluster connectivity and retry.")]
    Timeout,
    #[error("Could not open the pod log stream. Check cluster connectivity and TLS settings.")]
    Connection,
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error("Permission denied. The selected credentials need permission to get pods/log.")]
    Forbidden,
    #[error("The Kubernetes API could not find the pod or container logs.")]
    NotFound,
    #[error("The Kubernetes API returned HTTP {0} for the pod log request.")]
    Api(u16),
    #[error("The pod log snapshot exceeded its response limit.")]
    SnapshotTooLarge,
    #[error("The pod log stream was interrupted. Open it again to retry.")]
    Interrupted,
}

pub async fn stream_pod_logs(
    mut config: Config,
    pod: &str,
    options: PodLogOptions,
    lines: mpsc::Sender<String>,
) -> Result<(), PodLogError> {
    let namespace = config.default_namespace.clone();
    stream_with(&namespace, pod, options, None, lines, || {
        if has_credential_command(&config.auth_info) {
            return Err(PodLogError::CredentialCommandRequiresApproval);
        }
        config.default_retry = false;
        Client::try_from(config).map_err(|err| match err {
            kube::Error::Auth(_) => PodLogError::Credentials,
            kube::Error::ProxyProtocolUnsupported { .. }
            | kube::Error::ProxyProtocolDisabled { .. } => PodLogError::UnsupportedProxy,
            _ => PodLogError::ClientSetup,
        })
    })
    .await
}

pub(crate) async fn stream_with_client(
    client: &Client,
    pod: &str,
    options: PodLogOptions,
    lines: mpsc::Sender<String>,
) -> Result<(), PodLogError> {
    stream_with(
        client.default_namespace(),
        pod,
        options,
        None,
        lines,
        || Ok(client.clone()),
    )
    .await
}

pub(crate) async fn stream_current_snapshot(
    client: &Client,
    pod: &str,
    container: String,
    pod_uid: String,
    max_bytes: usize,
    lines: mpsc::Sender<String>,
) -> Result<(), PodLogError> {
    let options = PodLogOptions {
        container,
        follow: false,
        previous: false,
        expected_uid: Some(pod_uid),
    };
    stream_with(
        client.default_namespace(),
        pod,
        options,
        Some(max_bytes),
        lines,
        || Ok(client.clone()),
    )
    .await
}

async fn stream_with(
    namespace: &str,
    pod: &str,
    options: PodLogOptions,
    max_bytes: Option<usize>,
    lines: mpsc::Sender<String>,
    client: impl FnOnce() -> Result<Client, PodLogError>,
) -> Result<(), PodLogError> {
    forward_logs(
        async {
            let uid = options.expected_uid.clone();
            let (target, mut params) = log_request(namespace, pod, options)?;
            params.limit_bytes = max_bytes.map(|limit| limit as i64);
            let request = target
                .logs(pod, &params)
                .map_err(|_| PodLogError::InvalidPod)?;
            let client = client()?;
            if let Some(uid) = &uid {
                verify_pod(&client, &target, namespace, pod, uid).await?;
            }
            let response = tokio::time::timeout(OPEN_TIMEOUT, client.send(request.map(Into::into)))
                .await
                .map_err(|_| PodLogError::Timeout)?
                .map_err(|err| match err {
                    kube::Error::Auth(_) => PodLogError::Credentials,
                    err => credential_refresh_error(&err)
                        .map_or(PodLogError::Connection, PodLogError::CredentialRefresh),
                })?;
            if !response.status().is_success() {
                return Err(match response.status().as_u16() {
                    401 => PodLogError::Unauthorized,
                    403 => PodLogError::Forbidden,
                    404 => PodLogError::NotFound,
                    code => PodLogError::Api(code),
                });
            }
            // The logs subresource accepts only a name. Check identity again before releasing any lines.
            if let Some(uid) = &uid {
                verify_pod(&client, &target, namespace, pod, uid).await?;
            }
            Ok(response.into_body())
        },
        &lines,
        max_bytes,
    )
    .await
}

async fn verify_pod(
    client: &Client,
    target: &Request,
    namespace: &str,
    pod: &str,
    uid: &str,
) -> Result<(), PodLogError> {
    let request = target
        .get_metadata(pod, &GetParams::default())
        .map_err(|_| PodLogError::InvalidPod)?;
    let current: Value = request_json(client, request, "Pod metadata")
        .await
        .map_err(|error| match error {
            ResourceListError::Api { status: 404, .. } => PodLogError::PodChanged,
            ResourceListError::Unauthorized => PodLogError::Unauthorized,
            ResourceListError::CredentialRefresh(error) => PodLogError::CredentialRefresh(error),
            _ => PodLogError::PodVerification,
        })?;
    if current["kind"].as_str() != Some("PartialObjectMetadata")
        || current["apiVersion"].as_str() != Some("meta.k8s.io/v1")
    {
        return Err(PodLogError::PodVerification);
    }
    let metadata = &current["metadata"];
    if metadata["namespace"].as_str() != Some(namespace)
        || metadata["name"].as_str() != Some(pod)
        || metadata["uid"].as_str() != Some(uid)
    {
        return Err(PodLogError::PodChanged);
    }
    Ok(())
}

fn log_request(
    namespace: &str,
    pod: &str,
    options: PodLogOptions,
) -> Result<(Request, LogParams), PodLogError> {
    if namespace.len() > 63 || !dns_label_chars(namespace) {
        return Err(PodLogError::InvalidNamespace);
    }
    if pod.len() > 253 || !pod.split('.').all(dns_label_chars) {
        return Err(PodLogError::InvalidPod);
    }
    if options.container.len() > 63 || !dns_label_chars(&options.container) {
        return Err(PodLogError::InvalidContainer);
    }
    if options
        .expected_uid
        .as_deref()
        .is_some_and(|uid| !valid_resource_uid(uid))
    {
        return Err(PodLogError::PodChanged);
    }
    if options.previous && options.follow {
        return Err(PodLogError::PreviousFollow);
    }
    Ok((
        Request::new(Pod::url_path(&(), Some(namespace))),
        LogParams {
            container: Some(options.container),
            previous: options.previous,
            follow: options.follow,
            tail_lines: Some(TAIL_LINES),
            timestamps: true,
            ..LogParams::default()
        },
    ))
}

fn dns_label_chars(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

async fn forward_logs<B: BodyExt<Data: AsRef<[u8]>> + Unpin>(
    open: impl Future<Output = Result<B, PodLogError>>,
    lines: &mpsc::Sender<String>,
    mut bytes_remaining: Option<usize>,
) -> Result<(), PodLogError> {
    tokio::select! {
        biased;
        () = lines.closed() => Ok(()),
        result = async {
            let mut body = open.await?;
            let mut line = Vec::with_capacity(MAX_LINE_BYTES);
            let mut truncated = false;
            while let Some(frame) = body.frame().await {
                let frame = frame.map_err(|_| PodLogError::Interrupted)?;
                let Some(data) = frame.data_ref() else {
                    continue;
                };
                if let Some(left) = &mut bytes_remaining {
                    *left = left.checked_sub(data.as_ref().len()).ok_or(PodLogError::SnapshotTooLarge)?;
                }
                for segment in data.as_ref().split_inclusive(|&byte| byte == b'\n') {
                    let end = segment.ends_with(b"\n");
                    let bytes = &segment[..segment.len() - usize::from(end)];
                    let keep = bytes.len().min(MAX_LINE_BYTES - line.len());
                    line.extend_from_slice(&bytes[..keep]);
                    truncated |= keep < bytes.len();
                    if end {
                        if lines.send(decode_line(&line, truncated)).await.is_err() {
                            return Ok(());
                        }
                        line.clear();
                        truncated = false;
                    }
                }
            }
            if !line.is_empty() {
                let _ = lines.send(decode_line(&line, truncated)).await;
            }
            Ok(())
        } => result,
    }
}

fn decode_line(bytes: &[u8], truncated: bool) -> String {
    if truncated {
        format!("{} [line truncated]", String::from_utf8_lossy(bytes))
    } else {
        String::from_utf8_lossy(bytes.strip_suffix(b"\r").unwrap_or(bytes)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use http_body_util::channel::Channel;

    use super::*;

    fn options(previous: bool, follow: bool) -> PodLogOptions {
        PodLogOptions {
            container: "sidecar".into(),
            previous,
            follow,
            expected_uid: None,
        }
    }

    #[test]
    fn scopes_and_validates_log_requests() {
        for (previous, follow, flag) in [
            (true, false, "&previous=true"),
            (false, true, "&follow=true"),
            (false, false, ""),
        ] {
            let (target, params) =
                log_request("selected", "nginx.worker-2", options(previous, follow)).unwrap();
            let request = target.logs("nginx.worker-2", &params).unwrap();
            assert_eq!(request.method(), "GET");
            assert_eq!(
                request.uri().path(),
                "/api/v1/namespaces/selected/pods/nginx.worker-2/log"
            );
            assert_eq!(
                request.uri().query().unwrap().trim_start_matches('&'),
                format!("container=sidecar{flag}&tailLines=500&timestamps=true")
            );
        }
        assert!(log_request("selected", &"a".repeat(253), options(false, false)).is_ok());
        for invalid in [
            "",
            "..",
            "bad..pod",
            "bad.-pod",
            "bad/pod",
            "bad%2fpod",
            "Pod",
        ] {
            assert!(matches!(
                log_request("selected", invalid, options(false, false)),
                Err(PodLogError::InvalidPod)
            ));
        }
        assert!(matches!(
            log_request("selected.old", "pod", options(false, false)),
            Err(PodLogError::InvalidNamespace)
        ));
        assert!(matches!(
            log_request(
                "selected",
                "pod",
                PodLogOptions {
                    container: "sidecar&follow=true".into(),
                    ..options(false, false)
                }
            ),
            Err(PodLogError::InvalidContainer)
        ));
        assert!(matches!(
            log_request("selected", "pod", options(true, true)),
            Err(PodLogError::PreviousFollow)
        ));
    }

    #[tokio::test]
    async fn yields_logs_only_when_the_selected_identity_survives_stream_open() {
        use http::Response;
        use kube::client::Body;
        use tower::service_fn;

        for (before, after, expected) in [
            ("old-uid", "old-uid", true),
            ("old-uid", "replacement-uid", false),
            ("replacement-uid", "old-uid", false),
        ] {
            let mut requests = 0;
            let client = Client::new(
                service_fn(move |request: http::Request<Body>| {
                    requests += 1;
                    let path = request.uri().path();
                    let payload = match requests {
                        1 | 3 => {
                            assert_eq!(path, "/api/v1/namespaces/team/pods/web");
                            assert!(
                                request.headers()["accept"]
                                    .to_str()
                                    .unwrap()
                                    .contains("PartialObjectMetadata")
                            );
                            let uid = if requests == 1 { before } else { after };
                            serde_json::json!({
                                "apiVersion":"meta.k8s.io/v1", "kind":"PartialObjectMetadata",
                                "metadata":{"namespace":"team","name":"web","uid":uid},
                            })
                            .to_string()
                        }
                        2 if before == "old-uid" => {
                            assert_eq!(path, "/api/v1/namespaces/team/pods/web/log");
                            assert!(request.uri().query().unwrap().contains("container=sidecar"));
                            "fixture line\n".into()
                        }
                        _ => panic!("unexpected request"),
                    };
                    ready(Ok::<_, std::convert::Infallible>(Response::new(
                        Body::from(payload.into_bytes()),
                    )))
                }),
                "team",
            );
            let (send, mut receive) = mpsc::channel(1);
            let result = stream_with_client(
                &client,
                "web",
                PodLogOptions {
                    expected_uid: Some("old-uid".into()),
                    ..options(false, false)
                },
                send,
            )
            .await;
            if expected {
                result.unwrap();
                assert_eq!(receive.try_recv().unwrap(), "fixture line");
            } else {
                assert!(matches!(result, Err(PodLogError::PodChanged)));
                assert!(receive.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn rejects_credential_commands_before_opening_a_connection() {
        let mut config = Config::new("https://cluster.invalid".parse().unwrap());
        config.auth_info.exec = Some(kube::config::ExecConfig::default());
        let (lines, _output) = mpsc::channel(1);
        assert!(matches!(
            stream_pod_logs(config, "pod", options(false, false), lines).await,
            Err(PodLogError::CredentialCommandRequiresApproval)
        ));
    }

    #[tokio::test]
    async fn assembles_fragments_and_bounds_bad_lines() {
        const LONG: [u8; MAX_LINE_BYTES] = [b'x'; MAX_LINE_BYTES];
        let (mut transport, body) = Channel::<&[u8]>::new(5);
        for fragment in [
            &b"2026-11-30T00:00:00Z caf\xc3"[..],
            &b"\xa9\r\n\n"[..],
            &LONG,
            &b"discarded"[..],
            &b"\nbad\xff\nlast"[..],
        ] {
            transport.send_data(fragment).await.unwrap();
        }
        drop(transport);
        let (lines, mut output) = mpsc::channel(5);
        forward_logs(ready(Ok(body)), &lines, None).await.unwrap();
        assert_eq!(output.try_recv().unwrap(), "2026-11-30T00:00:00Z café");
        assert_eq!(output.try_recv().unwrap(), "");
        let oversized = output.try_recv().unwrap();
        let prefix = oversized.strip_suffix(" [line truncated]").unwrap();
        assert_eq!(prefix.as_bytes(), &LONG);
        assert_eq!(output.try_recv().unwrap(), "bad\u{fffd}");
        assert_eq!(output.try_recv().unwrap(), "last");
    }

    #[tokio::test]
    async fn stops_polling_transport_when_output_is_full_and_cancels_on_close() {
        let (mut transport, body) = Channel::<&[u8]>::new(2);
        transport.send_data(b"one\ntwo\n").await.unwrap();
        transport.send_data(b"three\n").await.unwrap();
        let (lines, mut output) = mpsc::channel(1);
        let mut stream = std::pin::pin!(forward_logs(ready(Ok(body)), &lines, None));

        tokio::select! {
            biased;
            result = &mut stream => panic!("stream should be backpressured: {result:?}"),
            () = ready(()) => {}
        }
        assert_eq!(transport.capacity(), 1);
        assert_eq!(output.try_recv().unwrap(), "one");
        output.close();
        stream.await.unwrap();
        assert!(transport.send_data(b"four\n").await.is_err());
        assert!(output.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancels_while_opening_or_waiting_for_data() {
        let (_transport, body) = Channel::<&[u8]>::new(1);
        let (lines, mut output) = mpsc::channel(1);
        let mut opening = std::pin::pin!(forward_logs(
            pending::<Result<Channel<&[u8]>, _>>(),
            &lines,
            None
        ));
        let mut reading = std::pin::pin!(forward_logs(ready(Ok(body)), &lines, None));
        tokio::select! {
            biased;
            result = &mut opening => panic!("expected pending open: {result:?}"),
            result = &mut reading => panic!("expected pending read: {result:?}"),
            () = ready(()) => {}
        }
        output.close();
        opening.await.unwrap();
        reading.await.unwrap();
    }

    #[tokio::test]
    async fn reports_interrupted_body_without_exposing_transport_details() {
        let (mut transport, body) = Channel::<&[u8], &str>::new(1);
        transport.send_data(b"first\npartial").await.unwrap();
        transport.abort("private transport details");
        let (lines, mut output) = mpsc::channel(2);
        assert!(matches!(
            forward_logs(ready(Ok(body)), &lines, None).await,
            Err(PodLogError::Interrupted)
        ));
        assert_eq!(output.try_recv().unwrap(), "first");
        assert!(output.try_recv().is_err());
    }
}
