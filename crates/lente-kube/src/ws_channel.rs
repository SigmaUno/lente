//! Minimal RFC 6455 client WebSocket and Kubernetes channel framing built over
//! `kube::Client::send` + `hyper::upgrade::on` without adding external crates.

use std::time::Duration;

use http::{Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use kube::Client;
use ring::{
    digest::{SHA1_FOR_LEGACY_USE_ONLY, digest},
    rand::{SecureRandom, SystemRandom},
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::kubeconfig::{ExecTrustError, credential_refresh_error};

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;

const OPCODE_CONT: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamProtocol {
    V4,
    V5,
}

impl StreamProtocol {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::V4 => "v4.channel.k8s.io",
            Self::V5 => "v5.channel.k8s.io",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "v4.channel.k8s.io" => Some(Self::V4),
            "v5.channel.k8s.io" => Some(Self::V5),
            _ => None,
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum WsError {
    #[error("authentication failed")]
    Unauthorized,
    #[error("permission denied")]
    Forbidden,
    #[error("not found")]
    NotFound,
    #[error("rate limited")]
    RateLimited,
    #[error("HTTP {0}")]
    Api(u16),
    #[error("credentials unavailable")]
    Credentials,
    #[error("{0}")]
    CredentialRefresh(ExecTrustError),
    #[error("timed out")]
    Timeout,
    #[error("connection failed")]
    Connection,
    #[error("server did not complete the Kubernetes WebSocket upgrade")]
    UnsupportedUpgrade,
    #[error("invalid WebSocket frame")]
    Protocol,
    #[error("WebSocket frame exceeded size limit")]
    FrameTooLarge,
}

pub(crate) struct UpgradedWs {
    pub(crate) protocol: StreamProtocol,
    pub(crate) stream: WsStream<TokioIo<hyper::upgrade::Upgraded>>,
}

/// Perform an authenticated HTTP/1.1 WebSocket upgrade via `kube::Client` and
/// verify the RFC 6455 handshake and negotiated Kubernetes subprotocol.
pub(crate) async fn connect_kubernetes_ws(
    client: &Client,
    uri: String,
    protocols: &[StreamProtocol],
) -> Result<UpgradedWs, WsError> {
    let mut nonce = [0u8; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| WsError::Connection)?;
    let key = base64_encode(&nonce);
    let expected_accept = websocket_accept(&key);
    let proto_header = protocols
        .iter()
        .map(|proto| proto.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let request = Request::builder()
        .method(http::Method::GET)
        .uri(uri)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, &key)
        .header(header::SEC_WEBSOCKET_PROTOCOL, &proto_header)
        .body(Vec::new())
        .map_err(|_| WsError::Connection)?;

    let response = tokio::time::timeout(OPEN_TIMEOUT, client.send(request.map(Into::into)))
        .await
        .map_err(|_| WsError::Timeout)?
        .map_err(|error| match error {
            kube::Error::Auth(_) => WsError::Credentials,
            error => credential_refresh_error(&error)
                .map_or(WsError::Connection, WsError::CredentialRefresh),
        })?;

    let status = response.status();
    if status != StatusCode::SWITCHING_PROTOCOLS {
        return Err(match status.as_u16() {
            401 => WsError::Unauthorized,
            403 => WsError::Forbidden,
            404 => WsError::NotFound,
            429 => WsError::RateLimited,
            400 | 405 | 406 | 426 | 501 => WsError::UnsupportedUpgrade,
            code => WsError::Api(code),
        });
    }

    let upgrade_ok = response
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let connection_ok = response
        .headers()
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });
    let accept_ok = response
        .headers()
        .get(header::SEC_WEBSOCKET_ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == expected_accept);
    let negotiated = response
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .and_then(StreamProtocol::parse)
        .filter(|proto| protocols.contains(proto));

    let Some(protocol) = negotiated.filter(|_| upgrade_ok && connection_ok && accept_ok) else {
        return Err(WsError::UnsupportedUpgrade);
    };

    let upgraded = tokio::time::timeout(OPEN_TIMEOUT, hyper::upgrade::on(response))
        .await
        .map_err(|_| WsError::Timeout)?
        .map_err(|_| WsError::UnsupportedUpgrade)?;

    Ok(UpgradedWs {
        protocol,
        stream: WsStream::new(TokioIo::new(upgraded)),
    })
}

pub(crate) struct WsStream<S> {
    io: S,
    rng: SystemRandom,
    closed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WsMessage {
    Binary(Vec<u8>),
    Text(Vec<u8>),
    Close,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsStream<S> {
    pub(crate) fn new(io: S) -> Self {
        Self {
            io,
            rng: SystemRandom::new(),
            closed: false,
        }
    }

    /// Send a Kubernetes channel-prefixed binary frame (`[channel_id, payload...]`).
    pub(crate) async fn send_channel(
        &mut self,
        channel: u8,
        payload: &[u8],
    ) -> Result<(), WsError> {
        if self.closed {
            return Err(WsError::Connection);
        }
        let mut frame = Vec::with_capacity(1 + payload.len());
        frame.push(channel);
        frame.extend_from_slice(payload);
        self.write_frame(OPCODE_BINARY, &frame).await
    }

    pub(crate) async fn send_close(&mut self) -> Result<(), WsError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        // Normal closure (1000).
        let _ = self.write_frame(OPCODE_CLOSE, &1000u16.to_be_bytes()).await;
        let _ = self.io.shutdown().await;
        Ok(())
    }

    /// Read the next complete Kubernetes channel frame, replying to pings
    /// automatically and returning `Ok(None)` on clean close / EOF.
    pub(crate) async fn recv_channel(&mut self) -> Result<Option<(u8, Vec<u8>)>, WsError> {
        loop {
            match self.read_message().await? {
                Some(WsMessage::Binary(mut data)) | Some(WsMessage::Text(mut data)) => {
                    if data.is_empty() {
                        continue;
                    }
                    let channel = data.remove(0);
                    return Ok(Some((channel, data)));
                }
                Some(WsMessage::Close) | None => return Ok(None),
            }
        }
    }

    async fn read_message(&mut self) -> Result<Option<WsMessage>, WsError> {
        let mut assembled = Vec::new();
        let mut message_opcode: Option<u8> = None;

        loop {
            let Some((fin, opcode, payload)) = self.read_frame().await? else {
                return Ok(None);
            };
            match opcode {
                OPCODE_PING => {
                    if payload.len() > 125 {
                        return Err(WsError::Protocol);
                    }
                    self.write_frame(OPCODE_PONG, &payload).await?;
                }
                OPCODE_PONG => {}
                OPCODE_CLOSE => {
                    if !self.closed {
                        self.closed = true;
                        let _ = self.write_frame(OPCODE_CLOSE, &1000u16.to_be_bytes()).await;
                    }
                    return Ok(Some(WsMessage::Close));
                }
                OPCODE_BINARY | OPCODE_TEXT => {
                    if message_opcode.is_some() {
                        return Err(WsError::Protocol);
                    }
                    if fin {
                        return Ok(Some(if opcode == OPCODE_BINARY {
                            WsMessage::Binary(payload)
                        } else {
                            WsMessage::Text(payload)
                        }));
                    }
                    message_opcode = Some(opcode);
                    assembled = payload;
                }
                OPCODE_CONT => {
                    let Some(initial) = message_opcode else {
                        return Err(WsError::Protocol);
                    };
                    if assembled.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                        return Err(WsError::FrameTooLarge);
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let data = std::mem::take(&mut assembled);
                        return Ok(Some(if initial == OPCODE_BINARY {
                            WsMessage::Binary(data)
                        } else {
                            WsMessage::Text(data)
                        }));
                    }
                }
                _ => return Err(WsError::Protocol),
            }
        }
    }

    async fn read_frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, WsError> {
        let mut header = [0u8; 2];
        match self.io.read_exact(&mut header).await {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(_) => return Err(WsError::Connection),
        }
        let fin = (header[0] & 0x80) != 0;
        if (header[0] & 0x70) != 0 {
            // RSV bits must be 0 when no extensions were negotiated.
            return Err(WsError::Protocol);
        }
        let opcode = header[0] & 0x0f;
        let masked = (header[1] & 0x80) != 0;
        let mut len = u64::from(header[1] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            self.io
                .read_exact(&mut ext)
                .await
                .map_err(|_| WsError::Connection)?;
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            self.io
                .read_exact(&mut ext)
                .await
                .map_err(|_| WsError::Connection)?;
            len = u64::from_be_bytes(ext);
        }
        if len > MAX_WS_FRAME_BYTES as u64 {
            return Err(WsError::FrameTooLarge);
        }
        let mask = if masked {
            let mut key = [0u8; 4];
            self.io
                .read_exact(&mut key)
                .await
                .map_err(|_| WsError::Connection)?;
            Some(key)
        } else {
            None
        };
        let mut payload = vec![0u8; len as usize];
        if !payload.is_empty() {
            self.io
                .read_exact(&mut payload)
                .await
                .map_err(|_| WsError::Connection)?;
        }
        if let Some(key) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= key[index % 4];
            }
        }
        Ok(Some((fin, opcode, payload)))
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
        let mut mask = [0u8; 4];
        self.rng.fill(&mut mask).map_err(|_| WsError::Connection)?;

        let mut header = Vec::with_capacity(14);
        header.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        header.extend_from_slice(&mask);

        let mut masked = payload.to_vec();
        for (index, byte) in masked.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }

        self.io
            .write_all(&header)
            .await
            .map_err(|_| WsError::Connection)?;
        self.io
            .write_all(&masked)
            .await
            .map_err(|_| WsError::Connection)?;
        self.io.flush().await.map_err(|_| WsError::Connection)?;
        Ok(())
    }
}

pub(crate) fn websocket_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.trim().as_bytes());
    input.extend_from_slice(WS_GUID);
    let hash = digest(&SHA1_FOR_LEGACY_USE_ONLY, &input);
    base64_encode(hash.as_ref())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn percent_encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    };

    use super::{OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG, websocket_accept};

    pub(crate) struct HandshakeRequest {
        pub(crate) request_line: String,
    }

    pub(crate) async fn accept_ws_handshake<S: AsyncRead + AsyncWrite + Unpin>(
        stream: &mut S,
        chosen_protocol: &str,
    ) -> HandshakeRequest {
        let mut reader = BufReader::new(&mut *stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).await.unwrap();
        let mut key = String::new();
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await.unwrap();
            if read == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("sec-websocket-key")
            {
                key = value.trim().to_owned();
            }
        }
        let accept = websocket_accept(&key);
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: {chosen_protocol}\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        HandshakeRequest {
            request_line: request_line.trim().to_owned(),
        }
    }

    pub(crate) async fn server_read_frame<S: AsyncRead + Unpin>(
        stream: &mut S,
    ) -> Option<(u8, Vec<u8>)> {
        let mut header = [0u8; 2];
        if stream.read_exact(&mut header).await.is_err() {
            return None;
        }
        let opcode = header[0] & 0x0f;
        let masked = (header[1] & 0x80) != 0;
        assert!(masked, "RFC 6455 requires client frames to be masked");
        let mut len = u64::from(header[1] & 0x7f);
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.ok()?;
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.ok()?;
            len = u64::from_be_bytes(ext);
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).await.ok()?;
        let mut payload = vec![0u8; len as usize];
        if !payload.is_empty() {
            stream.read_exact(&mut payload).await.ok()?;
        }
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
        Some((opcode, payload))
    }

    pub(crate) async fn server_write_binary<S: AsyncWrite + Unpin>(
        stream: &mut S,
        channel: u8,
        payload: &[u8],
    ) {
        let mut data = Vec::with_capacity(1 + payload.len());
        data.push(channel);
        data.extend_from_slice(payload);
        server_write_raw_frame(stream, OPCODE_BINARY, &data).await;
    }

    pub(crate) async fn server_write_ping<S: AsyncWrite + Unpin>(stream: &mut S, payload: &[u8]) {
        server_write_raw_frame(stream, OPCODE_PING, payload).await;
    }

    pub(crate) async fn server_write_close<S: AsyncWrite + Unpin>(stream: &mut S) {
        server_write_raw_frame(stream, OPCODE_CLOSE, &1000u16.to_be_bytes()).await;
    }

    pub(crate) async fn server_write_raw_frame<S: AsyncWrite + Unpin>(
        stream: &mut S,
        opcode: u8,
        payload: &[u8],
    ) {
        let mut frame = Vec::with_capacity(10 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        let _ = stream.write_all(&frame).await;
        let _ = stream.flush().await;
    }

    #[test]
    fn rfc6455_websocket_accept_matches_spec_vector() {
        // RFC 6455 Section 1.3 test vector
        assert_eq!(
            websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let _ = OPCODE_PONG;
    }
}
