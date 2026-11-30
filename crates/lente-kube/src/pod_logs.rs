use std::{future::Future, time::Duration};

use http_body_util::BodyExt;
use k8s_openapi::api::core::v1::Pod;
use kube::{
    Client, Config,
    api::{LogParams, Request, Resource},
};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::kubeconfig::has_credential_command;

const TAIL_LINES: i64 = 500;
const MAX_LINE_BYTES: usize = 16 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodLogOptions {
    pub container: String,
    pub previous: bool,
    pub follow: bool,
}

#[derive(Debug, Error)]
pub enum PodLogError {
    #[error("Enter a valid Kubernetes namespace name.")]
    InvalidNamespace,
    #[error("Select a pod with a valid Kubernetes name.")]
    InvalidPod,
    #[error("Select a container with a valid Kubernetes name.")]
    InvalidContainer,
    #[error("Previous container logs cannot be followed.")]
    PreviousFollow,
    #[error(
        "This context requires a credential command. Select a context with static credentials."
    )]
    CredentialCommandRequiresApproval,
    #[error("Could not load the configured Kubernetes credentials. Check the selected context.")]
    Credentials,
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
    #[error("The pod log stream was interrupted. Open it again to retry.")]
    Interrupted,
}

pub async fn stream_pod_logs(
    mut config: Config,
    pod: &str,
    options: PodLogOptions,
    lines: mpsc::Sender<String>,
) -> Result<(), PodLogError> {
    forward_logs(
        async {
            let (target, params) = log_request(&config.default_namespace, pod, options)?;
            let request = target
                .logs(pod, &params)
                .map_err(|_| PodLogError::InvalidPod)?;
            if has_credential_command(&config.auth_info) {
                return Err(PodLogError::CredentialCommandRequiresApproval);
            }
            config.default_retry = false;
            let client = Client::try_from(config).map_err(|err| match err {
                kube::Error::Auth(_) => PodLogError::Credentials,
                kube::Error::ProxyProtocolUnsupported { .. }
                | kube::Error::ProxyProtocolDisabled { .. } => PodLogError::UnsupportedProxy,
                _ => PodLogError::ClientSetup,
            })?;
            let response = tokio::time::timeout(OPEN_TIMEOUT, client.send(request.map(Into::into)))
                .await
                .map_err(|_| PodLogError::Timeout)?
                .map_err(|err| match err {
                    kube::Error::Auth(_) => PodLogError::Credentials,
                    _ => PodLogError::Connection,
                })?;
            if !response.status().is_success() {
                return Err(match response.status().as_u16() {
                    401 => PodLogError::Unauthorized,
                    403 => PodLogError::Forbidden,
                    404 => PodLogError::NotFound,
                    code => PodLogError::Api(code),
                });
            }
            Ok(response.into_body())
        },
        &lines,
    )
    .await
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
        forward_logs(ready(Ok(body)), &lines).await.unwrap();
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
        let mut stream = std::pin::pin!(forward_logs(ready(Ok(body)), &lines));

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
        let mut opening =
            std::pin::pin!(forward_logs(pending::<Result<Channel<&[u8]>, _>>(), &lines));
        let mut reading = std::pin::pin!(forward_logs(ready(Ok(body)), &lines));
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
            forward_logs(ready(Ok(body)), &lines).await,
            Err(PodLogError::Interrupted)
        ));
        assert_eq!(output.try_recv().unwrap(), "first");
        assert!(output.try_recv().is_err());
    }
}
