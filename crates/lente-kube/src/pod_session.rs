//! Interactive Pod container `exec` and `attach` sessions over Kubernetes
//! WebSocket channels (`v5.channel.k8s.io` / `v4.channel.k8s.io`).
//!
//! Lifecycle:
//! - Before opening a WebSocket stream, Lente reads the Pod and verifies its
//!   exact `(namespace, name, uid)` and container membership.
//! - Dropping `PodSessionHandle` or calling `close()` signals the background
//!   session task to send a WebSocket Close frame, shut down the socket, and exit.
//! - Session streams are strictly isolated from AI evidence collection.

use std::sync::Arc;

use k8s_openapi::{
    api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::Status, serde::Serialize,
};
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::{
    kubeconfig::ExecTrustError,
    resources::{
        ResourceListError, client, dns_label, dns_subdomain, request_json, valid_resource_uid,
        validate_namespace,
    },
    ws_channel::{StreamProtocol, WsError, connect_kubernetes_ws, percent_encode_query},
};

const CHANNEL_STDIN: u8 = 0;
const CHANNEL_STDOUT: u8 = 1;
const CHANNEL_STDERR: u8 = 2;
const CHANNEL_ERROR: u8 = 3;
const CHANNEL_RESIZE: u8 = 4;
const CHANNEL_CLOSE: u8 = 255;

const MAX_COMMAND_ARGS: usize = 32;
const MAX_ARG_BYTES: usize = 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024;
const INPUT_QUEUE_CAPACITY: usize = 64;
const OUTPUT_QUEUE_CAPACITY: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionMode {
    Exec { command: Vec<String> },
    Attach,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodSessionTarget {
    pub namespace: String,
    pub pod_name: String,
    pub pod_uid: String,
    pub container: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodSessionRequest {
    pub target: PodSessionTarget,
    pub mode: SessionMode,
    pub tty: bool,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodSessionExit {
    pub exit_code: Option<i32>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodSessionEvent {
    Output { stream: OutputStream, text: String },
    Exited(PodSessionExit),
    Closed,
    Error(PodSessionError),
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PodSessionError {
    #[error("The Pod session target or command is invalid.")]
    InvalidTarget,
    #[error("This Pod was replaced before the session started. Select the current Pod and retry.")]
    PodReplaced,
    #[error("The selected container does not exist on this Pod.")]
    ContainerNotFound,
    #[error("The selected credentials could not be used to open the Pod session.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error(
        "Permission denied. The selected credentials need permission to open this Pod session."
    )]
    Forbidden,
    #[error("The Pod or subresource was not found. Refresh the Pod list and retry.")]
    NotFound,
    #[error("The Kubernetes API is rate limiting session requests. Wait briefly and retry.")]
    RateLimited,
    #[error("The Kubernetes API did not complete the WebSocket session upgrade.")]
    UnsupportedUpgrade,
    #[error("The Kubernetes API returned HTTP {0} while opening the Pod session.")]
    Api(u16),
    #[error("The Pod session request timed out.")]
    Timeout,
    #[error("The Pod session disconnected.")]
    Connection,
    #[error("The Kubernetes API returned an invalid session frame.")]
    ProtocolError,
    #[error("The Kubernetes client could not be configured for this context.")]
    ClientSetup,
}

#[derive(Debug)]
enum ControlMessage {
    Stdin(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Close,
}

/// Active interactive Pod session handle.
///
/// Dropping the handle closes the control channel and aborts the background
/// task so the underlying WebSocket/TCP connection is released promptly.
pub struct PodSessionHandle {
    control: mpsc::Sender<ControlMessage>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PodSessionHandle {
    pub async fn send_input(&self, bytes: Vec<u8>) -> Result<(), PodSessionError> {
        if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
            return Err(PodSessionError::InvalidTarget);
        }
        self.control
            .send(ControlMessage::Stdin(bytes))
            .await
            .map_err(|_| PodSessionError::Connection)
    }

    pub fn try_send_input(&self, bytes: Vec<u8>) -> Result<(), PodSessionError> {
        if bytes.is_empty() || bytes.len() > MAX_INPUT_BYTES {
            return Err(PodSessionError::InvalidTarget);
        }
        self.control
            .try_send(ControlMessage::Stdin(bytes))
            .map_err(|_| PodSessionError::Connection)
    }

    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), PodSessionError> {
        if cols == 0 || rows == 0 {
            return Err(PodSessionError::InvalidTarget);
        }
        self.control
            .send(ControlMessage::Resize { cols, rows })
            .await
            .map_err(|_| PodSessionError::Connection)
    }

    pub fn try_resize(&self, cols: u16, rows: u16) -> Result<(), PodSessionError> {
        if cols == 0 || rows == 0 {
            return Err(PodSessionError::InvalidTarget);
        }
        self.control
            .try_send(ControlMessage::Resize { cols, rows })
            .map_err(|_| PodSessionError::Connection)
    }

    pub fn close(mut self) {
        let _ = self.control.try_send(ControlMessage::Close);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for PodSessionHandle {
    fn drop(&mut self) {
        let _ = self.control.try_send(ControlMessage::Close);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub async fn open_pod_session(
    config: Config,
    request: PodSessionRequest,
) -> Result<(PodSessionHandle, mpsc::Receiver<PodSessionEvent>), PodSessionError> {
    let kube_client = client(config).map_err(map_resource_error)?;
    open_with_client(&kube_client, request).await
}

pub(crate) async fn open_with_client(
    kube_client: &Client,
    request: PodSessionRequest,
) -> Result<(PodSessionHandle, mpsc::Receiver<PodSessionEvent>), PodSessionError> {
    validate_request(&request)?;
    verify_pod_identity(kube_client, &request.target).await?;

    let uri = build_session_uri(&request);
    let upgraded =
        connect_kubernetes_ws(kube_client, uri, &[StreamProtocol::V5, StreamProtocol::V4])
            .await
            .map_err(map_ws_error)?;

    let (control_tx, mut control_rx) = mpsc::channel::<ControlMessage>(INPUT_QUEUE_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel::<PodSessionEvent>(OUTPUT_QUEUE_CAPACITY);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let tty = request.tty;
    let initial_size = if tty && request.cols > 0 && request.rows > 0 {
        Some((request.cols, request.rows))
    } else {
        None
    };

    let task = tokio::spawn(async move {
        let mut ws = upgraded.stream;
        let protocol = upgraded.protocol;
        let mut stdout_utf8 = Utf8StreamDecoder::default();
        let mut stderr_utf8 = Utf8StreamDecoder::default();

        if let Some((cols, rows)) = initial_size
            && let Some(payload) = encode_resize(cols, rows)
            && ws.send_channel(CHANNEL_RESIZE, &payload).await.is_err()
        {
            let _ = event_tx
                .send(PodSessionEvent::Error(PodSessionError::Connection))
                .await;
            return;
        }

        let mut exit_reported = false;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => {
                    let _ = ws.send_close().await;
                    break;
                }
                msg = control_rx.recv() => {
                    match msg {
                        Some(ControlMessage::Stdin(bytes)) => {
                            if ws.send_channel(CHANNEL_STDIN, &bytes).await.is_err() {
                                let _ = event_tx.send(PodSessionEvent::Error(PodSessionError::Connection)).await;
                                break;
                            }
                        }
                        Some(ControlMessage::Resize { cols, rows }) => {
                            if tty && let Some(payload) = encode_resize(cols, rows) && ws.send_channel(CHANNEL_RESIZE, &payload).await.is_err() {
                                let _ = event_tx.send(PodSessionEvent::Error(PodSessionError::Connection)).await;
                                break;
                            }
                        }
                        Some(ControlMessage::Close) | None => {
                            if protocol == StreamProtocol::V5 {
                                let _ = ws.send_channel(CHANNEL_CLOSE, &[CHANNEL_STDIN]).await;
                            }
                            let _ = ws.send_close().await;
                            let _ = event_tx.send(PodSessionEvent::Closed).await;
                            break;
                        }
                    }
                }
                frame = ws.recv_channel() => {
                    match frame {
                        Ok(Some((CHANNEL_STDOUT, data))) => {
                            let text = stdout_utf8.push(&data);
                            if !text.is_empty() && event_tx.send(PodSessionEvent::Output { stream: OutputStream::Stdout, text }).await.is_err() {
                                let _ = ws.send_close().await;
                                break;
                            }
                        }
                        Ok(Some((CHANNEL_STDERR, data))) => {
                            let text = stderr_utf8.push(&data);
                            if !text.is_empty() && event_tx.send(PodSessionEvent::Output { stream: OutputStream::Stderr, text }).await.is_err() {
                                let _ = ws.send_close().await;
                                break;
                            }
                        }
                        Ok(Some((CHANNEL_ERROR, data))) => {
                            let exit = parse_status_exit(&data);
                            exit_reported = true;
                            let _ = event_tx.send(PodSessionEvent::Exited(exit)).await;
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            flush_decoders(&mut stdout_utf8, &mut stderr_utf8, &event_tx).await;
                            if !exit_reported {
                                let _ = event_tx.send(PodSessionEvent::Closed).await;
                            }
                            break;
                        }
                        Err(err) => {
                            flush_decoders(&mut stdout_utf8, &mut stderr_utf8, &event_tx).await;
                            let _ = event_tx.send(PodSessionEvent::Error(map_ws_error(err))).await;
                            break;
                        }
                    }
                }
            }
        }
    });

    Ok((
        PodSessionHandle {
            control: control_tx,
            stop: Some(stop_tx),
            task: Some(task),
        },
        event_rx,
    ))
}

async fn flush_decoders(
    stdout: &mut Utf8StreamDecoder,
    stderr: &mut Utf8StreamDecoder,
    tx: &mpsc::Sender<PodSessionEvent>,
) {
    let out = stdout.finish();
    if !out.is_empty() {
        let _ = tx
            .send(PodSessionEvent::Output {
                stream: OutputStream::Stdout,
                text: out,
            })
            .await;
    }
    let err = stderr.finish();
    if !err.is_empty() {
        let _ = tx
            .send(PodSessionEvent::Output {
                stream: OutputStream::Stderr,
                text: err,
            })
            .await;
    }
}

pub(crate) fn validate_pod_target(target: &PodSessionTarget) -> Result<(), PodSessionError> {
    validate_namespace(&target.namespace).map_err(|_| PodSessionError::InvalidTarget)?;
    if !dns_subdomain(&target.pod_name)
        || !valid_resource_uid(&target.pod_uid)
        || !dns_label(&target.container)
    {
        return Err(PodSessionError::InvalidTarget);
    }
    Ok(())
}

fn validate_request(request: &PodSessionRequest) -> Result<(), PodSessionError> {
    validate_pod_target(&request.target)?;
    if let SessionMode::Exec { command } = &request.mode {
        if command.is_empty() || command.len() > MAX_COMMAND_ARGS {
            return Err(PodSessionError::InvalidTarget);
        }
        if command
            .iter()
            .any(|arg| arg.is_empty() || arg.len() > MAX_ARG_BYTES || arg.contains('\0'))
        {
            return Err(PodSessionError::InvalidTarget);
        }
    }
    Ok(())
}

async fn verify_pod_identity(
    kube_client: &Client,
    target: &PodSessionTarget,
) -> Result<(), PodSessionError> {
    let request = Request::new(Pod::url_path(&(), Some(&target.namespace)))
        .get(&target.pod_name, &GetParams::default())
        .map_err(|_| PodSessionError::InvalidTarget)?;
    let pod: Pod = request_json(kube_client, request, "pod")
        .await
        .map_err(map_resource_error)?;
    let uid = pod.metadata.uid.as_deref().unwrap_or_default();
    let name = pod.metadata.name.as_deref().unwrap_or_default();
    let namespace = pod.metadata.namespace.as_deref().unwrap_or_default();
    if name != target.pod_name || namespace != target.namespace || uid != target.pod_uid {
        return Err(PodSessionError::PodReplaced);
    }
    let spec = pod.spec.as_ref();
    let has_container = spec.is_some_and(|spec| {
        spec.containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .any(|c| c.name == target.container)
    });
    if !has_container {
        return Err(PodSessionError::ContainerNotFound);
    }
    Ok(())
}

fn build_session_uri(request: &PodSessionRequest) -> String {
    let subresource = match &request.mode {
        SessionMode::Exec { .. } => "exec",
        SessionMode::Attach => "attach",
    };
    let mut query = vec![
        format!(
            "container={}",
            percent_encode_query(&request.target.container)
        ),
        "stdin=true".to_owned(),
        "stdout=true".to_owned(),
    ];
    if !request.tty {
        query.push("stderr=true".to_owned());
    }
    if request.tty {
        query.push("tty=true".to_owned());
    }
    if let SessionMode::Exec { command } = &request.mode {
        for arg in command {
            query.push(format!("command={}", percent_encode_query(arg)));
        }
    }
    format!(
        "/api/v1/namespaces/{}/pods/{}/{subresource}?{}",
        percent_encode_query(&request.target.namespace),
        percent_encode_query(&request.target.pod_name),
        query.join("&")
    )
}

#[derive(Serialize)]
#[serde(crate = "k8s_openapi::serde")]
struct ResizePayload {
    #[serde(rename = "Width")]
    width: u16,
    #[serde(rename = "Height")]
    height: u16,
}

fn encode_resize(cols: u16, rows: u16) -> Option<Vec<u8>> {
    serde_json::to_vec(&ResizePayload {
        width: cols,
        height: rows,
    })
    .ok()
}

fn parse_status_exit(bytes: &[u8]) -> PodSessionExit {
    let Ok(status) = serde_json::from_slice::<Status>(bytes) else {
        return PodSessionExit {
            exit_code: None,
            message: Some("Session ended with an unrecognized status payload.".into()),
        };
    };
    if status.status.as_deref() == Some("Success") {
        return PodSessionExit {
            exit_code: Some(0),
            message: None,
        };
    }
    let exit_code = status
        .details
        .as_ref()
        .and_then(|details| details.causes.as_ref())
        .and_then(|causes| {
            causes
                .iter()
                .find(|cause| cause.reason.as_deref() == Some("ExitCode"))
                .and_then(|cause| cause.message.as_deref())
                .and_then(|msg| msg.parse::<i32>().ok())
        });
    let message = status
        .reason
        .filter(|reason| !reason.is_empty() && reason != "NonZeroExitCode");
    PodSessionExit { exit_code, message }
}

/// Incremental UTF-8 decoder that buffers incomplete trailing multi-byte code
/// points across WebSocket frames so split characters never corrupt.
#[derive(Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        self.pending.extend_from_slice(chunk);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid_len = error.valid_up_to();
                    if valid_len > 0 {
                        out.push_str(
                            std::str::from_utf8(&self.pending[..valid_len])
                                .expect("valid_up_to guarantees valid UTF-8"),
                        );
                    }
                    if let Some(invalid_len) = error.error_len() {
                        out.push(char::REPLACEMENT_CHARACTER);
                        self.pending.drain(..valid_len + invalid_len);
                    } else {
                        self.pending.drain(..valid_len);
                        break;
                    }
                }
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let remainder = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        remainder
    }
}

fn map_resource_error(error: ResourceListError) -> PodSessionError {
    match error {
        ResourceListError::InvalidNamespace => PodSessionError::InvalidTarget,
        ResourceListError::Credentials | ResourceListError::CredentialCommandRequiresApproval => {
            PodSessionError::Credentials
        }
        ResourceListError::CredentialRefresh(err) => PodSessionError::CredentialRefresh(err),
        ResourceListError::Unauthorized => PodSessionError::Unauthorized,
        ResourceListError::Forbidden { .. } | ResourceListError::Api { status: 403, .. } => {
            PodSessionError::Forbidden
        }
        ResourceListError::NotFound { .. } | ResourceListError::Api { status: 404, .. } => {
            PodSessionError::NotFound
        }
        ResourceListError::RateLimited => PodSessionError::RateLimited,
        ResourceListError::Api { status, .. } => PodSessionError::Api(status),
        ResourceListError::Timeout(_) => PodSessionError::Timeout,
        ResourceListError::ClientSetup | ResourceListError::UnsupportedProxy => {
            PodSessionError::ClientSetup
        }
        _ => PodSessionError::Connection,
    }
}

fn map_ws_error(error: WsError) -> PodSessionError {
    match error {
        WsError::Unauthorized => PodSessionError::Unauthorized,
        WsError::Forbidden => PodSessionError::Forbidden,
        WsError::NotFound => PodSessionError::NotFound,
        WsError::RateLimited => PodSessionError::RateLimited,
        WsError::Api(code) => PodSessionError::Api(code),
        WsError::Credentials => PodSessionError::Credentials,
        WsError::CredentialRefresh(err) => PodSessionError::CredentialRefresh(err),
        WsError::Timeout => PodSessionError::Timeout,
        WsError::Connection => PodSessionError::Connection,
        WsError::UnsupportedUpgrade => PodSessionError::UnsupportedUpgrade,
        WsError::Protocol | WsError::FrameTooLarge => PodSessionError::ProtocolError,
    }
}

/// Share a validated Arc handle for tests/diagnostics without exposing internals.
#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send<T: Send>() {}
    assert_send::<PodSessionHandle>();
    assert_send::<Arc<PodSessionRequest>>();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::*;
    use crate::ws_channel::test_support::{
        accept_ws_handshake, server_read_frame, server_write_binary, server_write_close,
        server_write_ping,
    };

    const POD_JSON: &str = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"web-0","namespace":"team","uid":"uid-web-0"},"spec":{"containers":[{"name":"app","image":"busybox"}]}}"#;

    fn loopback_config(addr: std::net::SocketAddr) -> Config {
        let mut config = Config::new(format!("http://{addr}").parse().unwrap());
        config.default_namespace = "team".into();
        config.proxy_url = None;
        config
    }

    async fn read_http_request_line(stream: &mut tokio::net::TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut first = String::new();
        reader.read_line(&mut first).await.unwrap();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            if n == 0 || line == "\r\n" {
                break;
            }
        }
        first.trim().to_owned()
    }

    #[test]
    fn utf8_stream_decoder_preserves_multibyte_chars_across_frames() {
        let mut decoder = Utf8StreamDecoder::default();
        // "🚀" is [0xF0, 0x9F, 0x9A, 0x80]
        let bytes = "hello 🚀 world".as_bytes();
        let part1 = decoder.push(&bytes[..8]); // splits inside the 4-byte emoji
        let part2 = decoder.push(&bytes[8..]);
        assert_eq!(format!("{part1}{part2}"), "hello 🚀 world");
        assert!(decoder.finish().is_empty());
    }

    #[test]
    fn parses_kubernetes_exit_status_payloads() {
        assert_eq!(
            parse_status_exit(br#"{"status":"Success"}"#),
            PodSessionExit {
                exit_code: Some(0),
                message: None
            }
        );
        assert_eq!(
            parse_status_exit(
                br#"{"status":"Failure","reason":"NonZeroExitCode","details":{"causes":[{"reason":"ExitCode","message":"137"}]}}"#
            ),
            PodSessionExit {
                exit_code: Some(137),
                message: None
            }
        );
    }

    #[tokio::test]
    async fn exec_streams_utf8_handles_resize_and_reports_exit_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1. Pod identity verification GET
            let (mut s1, _) = listener.accept().await.unwrap();
            let line = read_http_request_line(&mut s1).await;
            assert_eq!(line, "GET /api/v1/namespaces/team/pods/web-0 HTTP/1.1");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{POD_JSON}",
                POD_JSON.len()
            );
            s1.write_all(resp.as_bytes()).await.unwrap();

            // 2. Exec WebSocket upgrade
            let (mut s2, _) = listener.accept().await.unwrap();
            let req = accept_ws_handshake(&mut s2, "v5.channel.k8s.io").await;
            assert!(
                req.request_line
                    .starts_with("GET /api/v1/namespaces/team/pods/web-0/exec?")
            );
            assert!(req.request_line.contains("container=app"));
            assert!(req.request_line.contains("tty=true"));
            assert!(req.request_line.contains("command=%2Fbin%2Fsh"));

            // Receive initial resize frame on channel 4
            let (op, frame) = server_read_frame(&mut s2).await.unwrap();
            assert_eq!(op, 2);
            assert_eq!(frame[0], CHANNEL_RESIZE);
            assert_eq!(&frame[1..], br#"{"Width":120,"Height":36}"#);

            // Send ping (client must auto-pong) while client also sends stdin + manual resize
            server_write_ping(&mut s2, b"hb").await;
            let mut saw_pong = false;
            let mut saw_stdin = false;
            let mut saw_resize = false;
            while !(saw_pong && saw_stdin && saw_resize) {
                let (op, payload) = server_read_frame(&mut s2).await.unwrap();
                match op {
                    0xA => {
                        assert_eq!(payload, b"hb");
                        saw_pong = true;
                    }
                    2 if payload.first() == Some(&CHANNEL_STDIN) => {
                        assert_eq!(&payload[1..], b"echo hi\n");
                        saw_stdin = true;
                    }
                    2 if payload.first() == Some(&CHANNEL_RESIZE) => {
                        assert_eq!(&payload[1..], br#"{"Width":80,"Height":24}"#);
                        saw_resize = true;
                    }
                    other => panic!("unexpected frame opcode={other} payload={payload:?}"),
                }
            }

            let msg = "ok ✓\n".as_bytes();
            server_write_binary(&mut s2, CHANNEL_STDOUT, &msg[..4]).await;
            server_write_binary(&mut s2, CHANNEL_STDOUT, &msg[4..]).await;
            server_write_binary(
                &mut s2,
                CHANNEL_ERROR,
                br#"{"status":"Failure","reason":"NonZeroExitCode","details":{"causes":[{"reason":"ExitCode","message":"2"}]}}"#,
            )
            .await;
            server_write_close(&mut s2).await;
        });

        let (handle, mut events) = open_pod_session(
            loopback_config(addr),
            PodSessionRequest {
                target: PodSessionTarget {
                    namespace: "team".into(),
                    pod_name: "web-0".into(),
                    pod_uid: "uid-web-0".into(),
                    container: "app".into(),
                },
                mode: SessionMode::Exec {
                    command: vec!["/bin/sh".into()],
                },
                tty: true,
                cols: 120,
                rows: 36,
            },
        )
        .await
        .unwrap();

        handle.send_input(b"echo hi\n".to_vec()).await.unwrap();
        handle.resize(80, 24).await.unwrap();

        let mut received = String::new();
        let mut exit = None;
        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
        {
            match event {
                PodSessionEvent::Output {
                    stream: OutputStream::Stdout,
                    text,
                } => received.push_str(&text),
                PodSessionEvent::Exited(status) => {
                    exit = Some(status);
                    break;
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(received, "ok ✓\n");
        assert_eq!(
            exit,
            Some(PodSessionExit {
                exit_code: Some(2),
                message: None
            })
        );
        handle.close();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn enforces_rbac_denial_and_pod_uid_replacement_before_upgrade() {
        // 1. Pod UID mismatch rejects before opening any WebSocket
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request_line(&mut s1).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{POD_JSON}",
                POD_JSON.len()
            );
            s1.write_all(resp.as_bytes()).await.unwrap();
        });
        let err = open_pod_session(
            loopback_config(addr),
            PodSessionRequest {
                target: PodSessionTarget {
                    namespace: "team".into(),
                    pod_name: "web-0".into(),
                    pod_uid: "different-uid".into(),
                    container: "app".into(),
                },
                mode: SessionMode::Attach,
                tty: false,
                cols: 80,
                rows: 24,
            },
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err, PodSessionError::PodReplaced);
        server.await.unwrap();

        // 2. RBAC 403 on /attach returns Forbidden
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_request_line(&mut s1).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{POD_JSON}",
                POD_JSON.len()
            );
            s1.write_all(resp.as_bytes()).await.unwrap();

            let (mut s2, _) = listener.accept().await.unwrap();
            let line = read_http_request_line(&mut s2).await;
            assert!(line.starts_with("GET /api/v1/namespaces/team/pods/web-0/attach?"));
            s2.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 16\r\nConnection: close\r\n\r\nsynthetic-secret",
            )
            .await
            .unwrap();
        });
        let err = open_pod_session(
            loopback_config(addr),
            PodSessionRequest {
                target: PodSessionTarget {
                    namespace: "team".into(),
                    pod_name: "web-0".into(),
                    pod_uid: "uid-web-0".into(),
                    container: "app".into(),
                },
                mode: SessionMode::Attach,
                tty: false,
                cols: 80,
                rows: 24,
            },
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err, PodSessionError::Forbidden);
        assert!(!err.to_string().contains("synthetic-secret"));
        server.await.unwrap();
    }
}
