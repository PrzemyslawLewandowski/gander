use crate::paths::AppPaths;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::debug;

const MAX_CONTROL_IPC_LEN: usize = 16 * 1024;
const CONTROL_IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Request sent from a transient CLI invocation (e.g. OS `gander://` URI click) to a running TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlIpcRequest {
    OpenInvite { uri: String },
}

/// Reply returned by the running TUI over the local control socket / named pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlIpcResponse {
    Accepted,
    Error { message: String },
}

async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(writer: &mut W, msg: &T) -> Result<()> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_CONTROL_IPC_LEN {
        bail!("control IPC message too large");
    }
    writer
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("failed reading control IPC length"),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_CONTROL_IPC_LEN {
        bail!("incoming control IPC message too large ({len})");
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .context("failed reading control IPC payload")?;
    let val = serde_json::from_slice(&buf).context("failed decoding control IPC JSON")?;
    Ok(Some(val))
}

/// Send a single `ControlIpcRequest` to a running `gander` TUI instance, if any is listening.
pub async fn send_control_request(
    paths: &AppPaths,
    req: &ControlIpcRequest,
) -> Result<ControlIpcResponse> {
    let sock_path = paths.control_socket_path();

    #[cfg(unix)]
    {
        let mut stream = tokio::time::timeout(
            CONTROL_IPC_TIMEOUT,
            tokio::net::UnixStream::connect(&sock_path),
        )
        .await
        .context("timed out connecting to running gander control socket")?
        .with_context(|| format!("could not connect to {}", sock_path.display()))?;

        tokio::time::timeout(CONTROL_IPC_TIMEOUT, write_frame(&mut stream, req))
            .await
            .context("timed out writing control IPC request")??;
        let reply: Option<ControlIpcResponse> =
            tokio::time::timeout(CONTROL_IPC_TIMEOUT, read_frame(&mut stream))
                .await
                .context("timed out waiting for control IPC reply")??;
        reply.context("control socket closed before reply")
    }

    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut client = ClientOptions::new()
            .open(&sock_path)
            .with_context(|| format!("could not open {}", sock_path.display()))?;
        tokio::time::timeout(CONTROL_IPC_TIMEOUT, write_frame(&mut client, req))
            .await
            .context("timed out writing control IPC request")??;
        let reply: Option<ControlIpcResponse> =
            tokio::time::timeout(CONTROL_IPC_TIMEOUT, read_frame(&mut client))
                .await
                .context("timed out waiting for control IPC reply")??;
        reply.context("control pipe closed before reply")
    }
}

/// Running local single-instance control IPC server owned by the TUI process.
pub struct ControlIpcServer {
    socket_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl ControlIpcServer {
    /// Bind the profile's single-instance control socket / named pipe and spawn its accept loop.
    pub async fn bind(paths: &AppPaths) -> Result<(Self, mpsc::UnboundedReceiver<ControlIpcRequest>)> {
        paths.ensure_dirs()?;
        let socket_path = paths.control_socket_path();
        let (tx, rx) = mpsc::unbounded_channel();

        #[cfg(unix)]
        let task = {
            use std::os::unix::fs::PermissionsExt;
            use tokio::net::{UnixListener, UnixStream};

            if socket_path.exists() {
                // Probe whether another live gander TUI owns this socket before removing stale file.
                if tokio::time::timeout(
                    Duration::from_millis(150),
                    UnixStream::connect(&socket_path),
                )
                .await
                .is_ok_and(|r| r.is_ok())
                {
                    bail!(
                        "another gander instance is already listening on {}",
                        socket_path.display()
                    );
                }
                let _ = std::fs::remove_file(&socket_path);
            }

            let listener = UnixListener::bind(&socket_path)
                .with_context(|| format!("failed to bind {}", socket_path.display()))?;
            let _ = std::fs::set_permissions(
                &socket_path,
                std::fs::Permissions::from_mode(0o600),
            );

            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let req: Result<Option<ControlIpcRequest>> =
                            read_frame(&mut stream).await;
                        match req {
                            Ok(Some(r)) => {
                                let resp = if tx.send(r).is_ok() {
                                    ControlIpcResponse::Accepted
                                } else {
                                    ControlIpcResponse::Error {
                                        message: "TUI event loop closed".into(),
                                    }
                                };
                                let _ = write_frame(&mut stream, &resp).await;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                debug!("control IPC read error: {e}");
                                let _ = write_frame(
                                    &mut stream,
                                    &ControlIpcResponse::Error {
                                        message: format!("{e}"),
                                    },
                                )
                                .await;
                            }
                        }
                    });
                }
            })
        };

        #[cfg(windows)]
        let task = {
            use tokio::net::windows::named_pipe::ServerOptions;

            // Create first pipe instance up front so bind fails cleanly if another TUI owns it.
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .create(&socket_path)
                .with_context(|| format!("failed to create {}", socket_path.display()))?;
            let pipe_path = socket_path.clone();

            tokio::spawn(async move {
                loop {
                    if server.connect().await.is_err() {
                        break;
                    }
                    let mut conn = server;
                    server = match ServerOptions::new()
                        .reject_remote_clients(true)
                        .create(&pipe_path)
                    {
                        Ok(next) => next,
                        Err(_) => break,
                    };
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let req: Result<Option<ControlIpcRequest>> = read_frame(&mut conn).await;
                        match req {
                            Ok(Some(r)) => {
                                let resp = if tx.send(r).is_ok() {
                                    ControlIpcResponse::Accepted
                                } else {
                                    ControlIpcResponse::Error {
                                        message: "TUI event loop closed".into(),
                                    }
                                };
                                let _ = write_frame(&mut conn, &resp).await;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                debug!("control pipe read error: {e}");
                                let _ = write_frame(
                                    &mut conn,
                                    &ControlIpcResponse::Error {
                                        message: format!("{e}"),
                                    },
                                )
                                .await;
                            }
                        }
                    });
                }
            })
        };

        Ok((Self { socket_path, task }, rx))
    }
}

impl Drop for ControlIpcServer {
    fn drop(&mut self) {
        self.task.abort();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket_path);
        #[cfg(not(unix))]
        let _ = &self.socket_path;
    }
}
