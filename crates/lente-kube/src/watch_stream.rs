use std::time::Duration;

use http_body_util::BodyExt;
use kube::{Client, client::Body};

use crate::kubeconfig::{ExecTrustError, credential_refresh_error};

pub(crate) const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const WATCH_SECONDS: u32 = 30;
pub(crate) const MIN_BACKOFF: Duration = Duration::from_millis(250);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(8);
pub(crate) const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;
const WATCH_DEADLINE: Duration = Duration::from_secs(WATCH_SECONDS as u64 + 5);
const MAX_VERSION_BYTES: usize = 256;

pub(crate) enum TransportError {
    Disconnected,
    Timeout,
    FrameTooLarge,
    Credentials,
    CredentialRefresh(ExecTrustError),
}

pub(crate) async fn open(
    client: &Client,
    request: http::Request<Vec<u8>>,
) -> Result<http::Response<Body>, TransportError> {
    tokio::time::timeout(OPEN_TIMEOUT, client.send(request.map(Into::into)))
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(|error| match error {
            kube::Error::Auth(_) => TransportError::Credentials,
            error => credential_refresh_error(&error).map_or(
                TransportError::Disconnected,
                TransportError::CredentialRefresh,
            ),
        })
}

pub(crate) async fn read_events<E: From<TransportError>>(
    mut body: Body,
    mut apply: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    tokio::time::timeout(WATCH_DEADLINE, async {
        let mut line = Vec::new();
        while let Some(frame) = body.frame().await {
            tokio::task::consume_budget().await;
            let frame = frame.map_err(|_| TransportError::Disconnected)?;
            let Some(data) = frame.data_ref() else {
                continue;
            };
            if data.len() > MAX_EVENT_BYTES {
                return Err(TransportError::FrameTooLarge.into());
            }
            for segment in data.split_inclusive(|&byte| byte == b'\n') {
                let (bytes, end) = segment
                    .strip_suffix(b"\n")
                    .map_or((segment, false), |payload| (payload, true));
                if bytes.len() > MAX_EVENT_BYTES - line.len() {
                    return Err(TransportError::FrameTooLarge.into());
                }
                line.extend_from_slice(bytes);
                if end {
                    if !line.iter().all(u8::is_ascii_whitespace) {
                        apply(&line)?;
                    }
                    line.clear();
                }
                tokio::task::consume_budget().await;
            }
        }
        // An unterminated record may be incomplete. Resume from the last applied version.
        Ok(())
    })
    .await
    .map_err(|_| TransportError::Timeout)?
}

pub(crate) fn checked_version(version: Option<String>) -> Option<String> {
    version.filter(|version| {
        !version.is_empty()
            && version != "0"
            && version.len() <= MAX_VERSION_BYTES
            && !version.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}
