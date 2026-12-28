use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fleet_core::ObservedHost;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub const SOCKET_FILENAME: &str = "fleetd.sock";

/// Return the Unix domain socket path `<data_dir>/fleetd.sock`.
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET_FILENAME)
}

/// Requests sent from CLI commands to a running `fleet daemon` over `fleetd.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    Invite,
    EmitPush {
        repo: String,
        branch: String,
        sha: String,
        pushed_by: String,
    },
    PublishDesired {
        rel_path: String,
        bytes: Vec<u8>,
    },
    Refresh,
    Ping,
}

/// Responses returned by `fleet daemon` over `fleetd.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        node_id: String,
        host: String,
    },
    Status {
        local_host: String,
        node_id: String,
        observed: BTreeMap<String, ObservedHost>,
    },
    Invite {
        ticket: String,
    },
    Ok {
        message: String,
    },
    Error {
        message: String,
    },
}

/// Send a single newline-delimited JSON RPC request to `<data_dir>/fleetd.sock`.
pub async fn send_request(data_dir: &Path, req: &IpcRequest) -> Result<IpcResponse> {
    let sock = socket_path(data_dir);
    let stream = UnixStream::connect(&sock)
        .await
        .with_context(|| format!("connect to fleet daemon socket {}", sock.display()))?;

    let (reader, mut writer) = stream.into_split();
    let mut line = serde_json::to_string(req).context("serialize IPC request")?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .context("write IPC request")?;
    writer.flush().await.context("flush IPC request")?;

    let mut buf_reader = BufReader::new(reader);
    let mut resp_line = String::new();
    let n = buf_reader
        .read_line(&mut resp_line)
        .await
        .context("read IPC response")?;
    if n == 0 {
        anyhow::bail!("fleet daemon closed IPC connection without responding");
    }

    let resp: IpcResponse =
        serde_json::from_str(resp_line.trim()).context("parse IPC response JSON")?;
    Ok(resp)
}

/// Best-effort send `IpcRequest::Refresh` to the local `fleetd` socket.
///
/// Returns `Some(message)` when the daemon acknowledges with `IpcResponse::Ok`,
/// and `None` when the daemon is not running, unreachable, or returns an error.
pub async fn try_refresh(data_dir: &Path) -> Option<String> {
    match send_request(data_dir, &IpcRequest::Refresh).await {
        Ok(IpcResponse::Ok { message }) => Some(message),
        _ => None,
    }
}

/// Serve a single IPC client connection using newline-delimited JSON.
pub async fn handle_stream<F, Fut>(stream: UnixStream, handler: F) -> Result<()>
where
    F: FnOnce(IpcRequest) -> Fut,
    Fut: Future<Output = IpcResponse>,
{
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut req_line = String::new();
    let n = buf_reader
        .read_line(&mut req_line)
        .await
        .context("read IPC request line")?;
    if n == 0 {
        return Ok(());
    }

    let resp = match serde_json::from_str::<IpcRequest>(req_line.trim()) {
        Ok(req) => handler(req).await,
        Err(err) => IpcResponse::Error {
            message: format!("invalid IPC request: {err}"),
        },
    };

    let mut out = serde_json::to_string(&resp).context("serialize IPC response")?;
    out.push('\n');
    writer
        .write_all(out.as_bytes())
        .await
        .context("write IPC response")?;
    writer.flush().await.context("flush IPC response")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::net::UnixListener;

    fn temp_data_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000;
        let dir = PathBuf::from("/tmp").join(format!("fl-{label}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn refresh_request_roundtrip_and_try_refresh_ok() {
        let dir = temp_data_dir("refresh-ok");
        let sock = socket_path(&dir);
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_stream(stream, |req| async move {
                assert!(matches!(req, IpcRequest::Refresh));
                IpcResponse::Ok {
                    message: "refreshed observed/host-a (rev=abc1234)".to_string(),
                }
            })
            .await
            .unwrap();
        });

        let msg = try_refresh(&dir).await;
        assert_eq!(
            msg.as_deref(),
            Some("refreshed observed/host-a (rev=abc1234)")
        );
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn try_refresh_returns_none_on_daemon_error() {
        let dir = temp_data_dir("refresh-err");
        let sock = socket_path(&dir);
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_stream(stream, |req| async move {
                assert!(matches!(req, IpcRequest::Refresh));
                IpcResponse::Error {
                    message: "probe failed".to_string(),
                }
            })
            .await
            .unwrap();
        });

        assert_eq!(try_refresh(&dir).await, None);
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn try_refresh_returns_none_when_daemon_absent() {
        let dir = temp_data_dir("refresh-absent");
        assert!(!socket_path(&dir).exists());
        assert_eq!(try_refresh(&dir).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
