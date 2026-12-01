//! Localhost-only (`127.0.0.1`) Pod port forwarding over Kubernetes
//! `v4.channel.k8s.io` WebSocket subprotocol.
//!
//! Lifecycle:
//! - Verifies exact Pod `(namespace, name, uid)` before binding.
//! - Always binds exclusively to `127.0.0.1` (never `0.0.0.0`).
//! - Caps concurrent forwarded connections to stay bounded.
//! - Calling `stop()` or dropping `PortForwardHandle` closes the listener and
//!   aborts all active tunnel tasks so the local port is released immediately.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use k8s_openapi::api::core::v1::Pod;
use kube::{
    Client, Config,
    api::{GetParams, Request, Resource},
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
};

use crate::{
    kubeconfig::ExecTrustError,
    resources::{
        ResourceListError, client, dns_subdomain, request_json, valid_resource_uid,
        validate_namespace,
    },
    ws_channel::{StreamProtocol, WsError, connect_kubernetes_ws, percent_encode_query},
};

const DATA_CHANNEL: u8 = 0;
const ERROR_CHANNEL: u8 = 1;
const MAX_CONCURRENT_CONNS: usize = 32;
const IO_CHUNK_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForwardRequest {
    pub namespace: String,
    pub pod_name: String,
    pub pod_uid: String,
    pub local_port: u16,
    pub remote_port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForwardState {
    pub local_addr: SocketAddr,
    pub remote_port: u16,
    pub active_connections: usize,
    pub total_connections: usize,
    pub last_error: Option<PortForwardError>,
    pub stopped: bool,
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PortForwardError {
    #[error("Enter a valid Pod target and a remote port between 1 and 65535.")]
    InvalidTarget,
    #[error("This Pod was replaced. Select the current Pod before forwarding ports.")]
    PodReplaced,
    #[error(
        "Local port {0} on 127.0.0.1 is already in use. Choose another port or use 0 for automatic selection."
    )]
    PortInUse(u16),
    #[error("Could not bind a local listener on 127.0.0.1.")]
    BindFailed,
    #[error("The selected credentials could not be used for port forwarding.")]
    Credentials,
    #[error("Could not refresh Kubernetes credentials. {0}")]
    CredentialRefresh(ExecTrustError),
    #[error("The Kubernetes API rejected the credentials. Refresh them and retry.")]
    Unauthorized,
    #[error(
        "Permission denied. The selected credentials need permission to create pods/portforward in this namespace."
    )]
    Forbidden,
    #[error("The Pod was not found. Refresh the Pod list and retry.")]
    NotFound,
    #[error("The Kubernetes API is rate limiting port-forward requests. Wait briefly and retry.")]
    RateLimited,
    #[error("The Kubernetes API did not complete the port-forward WebSocket upgrade.")]
    UnsupportedUpgrade,
    #[error("The Kubernetes API returned HTTP {0} while opening port forwarding.")]
    Api(u16),
    #[error("The port-forward request timed out.")]
    Timeout,
    #[error("The port-forward connection closed unexpectedly.")]
    Connection,
    #[error("The Kubernetes API returned an invalid port-forward frame.")]
    ProtocolError,
    #[error("The Kubernetes client could not be configured for this context.")]
    ClientSetup,
}

/// Owns the localhost `TcpListener` and all spawned connection tasks.
/// Dropping or calling `stop()` cancels the accept loop and aborts active
/// tunnels, releasing the bound `127.0.0.1` socket immediately.
pub struct PortForwardHandle {
    local_addr: SocketAddr,
    remote_port: u16,
    stop_tx: watch::Sender<bool>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl PortForwardHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn remote_port(&self) -> u16 {
        self.remote_port
    }

    pub fn stop(mut self) {
        let _ = self.stop_tx.send(true);
        // Leave the accept task to exit cleanly via `stop_rx` and drop its
        // listener & child tasks promptly; dropping without `stop()` aborts.
        let _ = self.accept_task.take();
    }
}

impl Drop for PortForwardHandle {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
    }
}

pub async fn start_port_forward(
    config: Config,
    request: PortForwardRequest,
) -> Result<(PortForwardHandle, watch::Receiver<PortForwardState>), PortForwardError> {
    let kube_client = client(config).map_err(map_resource_error)?;
    start_with_client(&kube_client, request).await
}

pub(crate) async fn start_with_client(
    kube_client: &Client,
    request: PortForwardRequest,
) -> Result<(PortForwardHandle, watch::Receiver<PortForwardState>), PortForwardError> {
    validate_request(&request)?;
    verify_pod_identity(kube_client, &request).await?;

    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, request.local_port));
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| match err.kind() {
            ErrorKind::AddrInUse => PortForwardError::PortInUse(request.local_port),
            _ => PortForwardError::BindFailed,
        })?;
    let local_addr = listener
        .local_addr()
        .map_err(|_| PortForwardError::BindFailed)?;

    let (state_tx, state_rx) = watch::channel(PortForwardState {
        local_addr,
        remote_port: request.remote_port,
        active_connections: 0,
        total_connections: 0,
        last_error: None,
        stopped: false,
    });
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let client = kube_client.clone();
    let uri = build_portforward_uri(&request);
    let remote_port = request.remote_port;
    let active_counter = Arc::new(AtomicUsize::new(0));
    let total_counter = Arc::new(AtomicUsize::new(0));
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

    let accept_task = tokio::spawn(async move {
        let mut child_tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = child_tasks.join_next(), if !child_tasks.is_empty() => {}
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let client = client.clone();
                    let uri = uri.clone();
                    let active = Arc::clone(&active_counter);
                    let total = Arc::clone(&total_counter);
                    let state_tx = state_tx.clone();
                    let mut conn_stop = stop_rx.clone();
                    child_tasks.spawn(async move {
                        let _permit = permit;
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        let count = total.fetch_add(1, Ordering::SeqCst) + 1;
                        state_tx.send_modify(|state| {
                            state.active_connections = current;
                            state.total_connections = count;
                        });

                        let result = tokio::select! {
                            biased;
                            _ = conn_stop.changed() => Ok(()),
                            res = forward_connection(client, uri, remote_port, stream) => res,
                        };

                        let remaining = active.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
                        state_tx.send_modify(|state| {
                            state.active_connections = remaining;
                            if let Err(err) = result {
                                state.last_error = Some(err);
                            }
                        });
                    });
                }
            }
        }
        drop(listener);
        child_tasks.abort_all();
        while child_tasks.join_next().await.is_some() {}
        state_tx.send_modify(|state| {
            state.active_connections = 0;
            state.stopped = true;
        });
    });

    Ok((
        PortForwardHandle {
            local_addr,
            remote_port,
            stop_tx,
            accept_task: Some(accept_task),
        },
        state_rx,
    ))
}

async fn forward_connection(
    kube_client: Client,
    uri: String,
    remote_port: u16,
    mut tcp: TcpStream,
) -> Result<(), PortForwardError> {
    let upgraded = connect_kubernetes_ws(&kube_client, uri, &[StreamProtocol::V4])
        .await
        .map_err(map_ws_error)?;
    let mut ws = upgraded.stream;

    let expected_port_bytes = remote_port.to_le_bytes();
    let mut data_header_seen = false;
    let mut error_header_seen = false;
    let mut buf = vec![0u8; IO_CHUNK_BYTES];

    loop {
        tokio::select! {
            read = tcp.read(&mut buf) => {
                match read {
                    Ok(0) => {
                        let _ = ws.send_close().await;
                        return Ok(());
                    }
                    Ok(n) => {
                        ws.send_channel(DATA_CHANNEL, &buf[..n])
                            .await
                            .map_err(map_ws_error)?;
                    }
                    Err(_) => {
                        let _ = ws.send_close().await;
                        return Ok(());
                    }
                }
            }
            frame = ws.recv_channel() => {
                match frame {
                    Ok(Some((DATA_CHANNEL, payload))) => {
                        let slice = if !data_header_seen {
                            if payload.len() < 2 || payload[..2] != expected_port_bytes {
                                return Err(PortForwardError::ProtocolError);
                            }
                            data_header_seen = true;
                            &payload[2..]
                        } else {
                            payload.as_slice()
                        };
                        if !slice.is_empty() && tcp.write_all(slice).await.is_err() {
                            let _ = ws.send_close().await;
                            return Ok(());
                        }
                    }
                    Ok(Some((ERROR_CHANNEL, payload))) => {
                        let slice = if !error_header_seen {
                            if payload.len() < 2 || payload[..2] != expected_port_bytes {
                                return Err(PortForwardError::ProtocolError);
                            }
                            error_header_seen = true;
                            &payload[2..]
                        } else {
                            payload.as_slice()
                        };
                        if !slice.is_empty() {
                            let _ = ws.send_close().await;
                            return Err(PortForwardError::Connection);
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let _ = tcp.shutdown().await;
                        return Ok(());
                    }
                    Err(err) => return Err(map_ws_error(err)),
                }
            }
        }
    }
}

fn validate_request(request: &PortForwardRequest) -> Result<(), PortForwardError> {
    validate_namespace(&request.namespace).map_err(|_| PortForwardError::InvalidTarget)?;
    if !dns_subdomain(&request.pod_name)
        || !valid_resource_uid(&request.pod_uid)
        || request.remote_port == 0
    {
        return Err(PortForwardError::InvalidTarget);
    }
    Ok(())
}

async fn verify_pod_identity(
    kube_client: &Client,
    request: &PortForwardRequest,
) -> Result<(), PortForwardError> {
    let req = Request::new(Pod::url_path(&(), Some(&request.namespace)))
        .get(&request.pod_name, &GetParams::default())
        .map_err(|_| PortForwardError::InvalidTarget)?;
    let pod: Pod = request_json(kube_client, req, "pod")
        .await
        .map_err(map_resource_error)?;
    let uid = pod.metadata.uid.as_deref().unwrap_or_default();
    let name = pod.metadata.name.as_deref().unwrap_or_default();
    let namespace = pod.metadata.namespace.as_deref().unwrap_or_default();
    if name != request.pod_name || namespace != request.namespace || uid != request.pod_uid {
        return Err(PortForwardError::PodReplaced);
    }
    Ok(())
}

fn build_portforward_uri(request: &PortForwardRequest) -> String {
    format!(
        "/api/v1/namespaces/{}/pods/{}/portforward?ports={}",
        percent_encode_query(&request.namespace),
        percent_encode_query(&request.pod_name),
        request.remote_port
    )
}

fn map_resource_error(error: ResourceListError) -> PortForwardError {
    match error {
        ResourceListError::InvalidNamespace => PortForwardError::InvalidTarget,
        ResourceListError::Credentials | ResourceListError::CredentialCommandRequiresApproval => {
            PortForwardError::Credentials
        }
        ResourceListError::CredentialRefresh(err) => PortForwardError::CredentialRefresh(err),
        ResourceListError::Unauthorized => PortForwardError::Unauthorized,
        ResourceListError::Forbidden { .. } | ResourceListError::Api { status: 403, .. } => {
            PortForwardError::Forbidden
        }
        ResourceListError::NotFound { .. } | ResourceListError::Api { status: 404, .. } => {
            PortForwardError::NotFound
        }
        ResourceListError::RateLimited => PortForwardError::RateLimited,
        ResourceListError::Api { status, .. } => PortForwardError::Api(status),
        ResourceListError::Timeout(_) => PortForwardError::Timeout,
        ResourceListError::ClientSetup | ResourceListError::UnsupportedProxy => {
            PortForwardError::ClientSetup
        }
        _ => PortForwardError::Connection,
    }
}

fn map_ws_error(error: WsError) -> PortForwardError {
    match error {
        WsError::Unauthorized => PortForwardError::Unauthorized,
        WsError::Forbidden => PortForwardError::Forbidden,
        WsError::NotFound => PortForwardError::NotFound,
        WsError::RateLimited => PortForwardError::RateLimited,
        WsError::Api(code) => PortForwardError::Api(code),
        WsError::Credentials => PortForwardError::Credentials,
        WsError::CredentialRefresh(err) => PortForwardError::CredentialRefresh(err),
        WsError::Timeout => PortForwardError::Timeout,
        WsError::Connection => PortForwardError::Connection,
        WsError::UnsupportedUpgrade => PortForwardError::UnsupportedUpgrade,
        WsError::Protocol | WsError::FrameTooLarge => PortForwardError::ProtocolError,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;
    use crate::ws_channel::test_support::{
        accept_ws_handshake, server_read_frame, server_write_binary, server_write_close,
    };

    const POD_JSON: &str = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-0","namespace":"team","uid":"uid-api-0"},"spec":{"containers":[{"name":"app","image":"nginx"}]}}"#;

    fn loopback_config(addr: SocketAddr) -> Config {
        let mut config = Config::new(format!("http://{addr}").parse().unwrap());
        config.default_namespace = "team".into();
        config.proxy_url = None;
        config
    }

    async fn respond_pod_ok(listener: &TcpListener) {
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut s1);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{POD_JSON}",
            POD_JSON.len()
        );
        s1.write_all(resp.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn forwards_localhost_tcp_over_kubernetes_ws_and_releases_socket_on_stop() {
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            respond_pod_ok(&api_listener).await;

            // Accept portforward WebSocket connection
            let (mut s2, _) = api_listener.accept().await.unwrap();
            let req = accept_ws_handshake(&mut s2, "v4.channel.k8s.io").await;
            assert_eq!(
                req.request_line,
                "GET /api/v1/namespaces/team/pods/api-0/portforward?ports=8080 HTTP/1.1"
            );

            // Send initial 2-byte little-endian port headers on data (0) and error (1)
            let port_le = 8080u16.to_le_bytes();
            server_write_binary(&mut s2, DATA_CHANNEL, &port_le).await;
            server_write_binary(&mut s2, ERROR_CHANNEL, &port_le).await;

            // Read forwarded client bytes on channel 0 and echo them back
            let (_, payload) = server_read_frame(&mut s2).await.unwrap();
            assert_eq!(payload[0], DATA_CHANNEL);
            assert_eq!(&payload[1..], b"ping-lente");
            server_write_binary(&mut s2, DATA_CHANNEL, b"pong-lente").await;
            server_write_close(&mut s2).await;
        });

        let (handle, mut state_rx) = start_port_forward(
            loopback_config(api_addr),
            PortForwardRequest {
                namespace: "team".into(),
                pod_name: "api-0".into(),
                pod_uid: "uid-api-0".into(),
                local_port: 0,
                remote_port: 8080,
            },
        )
        .await
        .unwrap();

        let bound_addr = handle.local_addr();
        assert_eq!(bound_addr.ip(), Ipv4Addr::LOCALHOST);

        let mut client_tcp = TcpStream::connect(bound_addr).await.unwrap();
        client_tcp.write_all(b"ping-lente").await.unwrap();
        let mut reply = [0u8; 10];
        tokio::time::timeout(Duration::from_secs(3), client_tcp.read_exact(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply, b"pong-lente");
        drop(client_tcp);

        server.await.unwrap();
        assert_eq!(state_rx.borrow().total_connections, 1);

        // Stopping releases the local socket immediately so re-binding succeeds
        handle.stop();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !state_rx.borrow().stopped {
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let rebound = TcpListener::bind(bound_addr).await;
        assert!(rebound.is_ok(), "local port should be released after stop");
    }

    #[tokio::test]
    async fn reports_port_collision_and_rbac_denial() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let busy_port = occupied.local_addr().unwrap().port();

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            respond_pod_ok(&api_listener).await;
        });

        let err = start_port_forward(
            loopback_config(api_addr),
            PortForwardRequest {
                namespace: "team".into(),
                pod_name: "api-0".into(),
                pod_uid: "uid-api-0".into(),
                local_port: busy_port,
                remote_port: 80,
            },
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err, PortForwardError::PortInUse(busy_port));
        server.await.unwrap();
        drop(occupied);

        // RBAC 403 on portforward surfaces in state.last_error
        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            respond_pod_ok(&api_listener).await;
            let (mut s2, _) = api_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut s2);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            s2.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        });

        let (handle, mut state_rx) = start_port_forward(
            loopback_config(api_addr),
            PortForwardRequest {
                namespace: "team".into(),
                pod_name: "api-0".into(),
                pod_uid: "uid-api-0".into(),
                local_port: 0,
                remote_port: 80,
            },
        )
        .await
        .unwrap();

        let _conn = TcpStream::connect(handle.local_addr()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if state_rx.borrow().last_error == Some(PortForwardError::Forbidden) {
                    break;
                }
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        handle.stop();
        server.await.unwrap();
    }
}
