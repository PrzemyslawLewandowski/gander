use crate::protocol::{FRAME_FLAG_KEYFRAME, MAX_VIDEO_FRAME_LEN};
use anyhow::{Context, Result, bail};
use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const IPC_TAG_VIDEO_FRAME: u8 = 0x01;
const IPC_TAG_REQUEST_KEYFRAME: u8 = 0x02;
const IPC_TAG_STOP: u8 = 0x03;
const IPC_TAG_VIEWER_CLOSED: u8 = 0x04;
const IPC_TAG_ERROR: u8 = 0x05;

/// Binary IPC messages exchanged between `gander` (TUI) and `gander-video-worker`
/// over a Unix Domain Socket (Linux/macOS) or Named Pipe (Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcMessage {
    VideoFrame {
        pts_ns: u64,
        flags: u8,
        data: Bytes,
    },
    RequestKeyframe,
    Stop,
    ViewerClosed,
    Error(String),
}

impl IpcMessage {
    pub fn is_keyframe(&self) -> bool {
        match self {
            IpcMessage::VideoFrame { flags, .. } => (*flags & FRAME_FLAG_KEYFRAME) != 0,
            _ => false,
        }
    }
}

/// Write an IPC message framed as `[u8 tag][u32 be payload_len][payload]`.
pub async fn write_ipc_msg<W: AsyncWrite + Unpin>(writer: &mut W, msg: &IpcMessage) -> Result<()> {
    match msg {
        IpcMessage::VideoFrame {
            pts_ns,
            flags,
            data,
        } => {
            let payload_len = 9usize + data.len();
            if payload_len > MAX_VIDEO_FRAME_LEN {
                bail!("IPC video frame too large ({payload_len} > {MAX_VIDEO_FRAME_LEN})");
            }
            let mut header = [0u8; 14];
            header[0] = IPC_TAG_VIDEO_FRAME;
            header[1..5].copy_from_slice(&(payload_len as u32).to_be_bytes());
            header[5..13].copy_from_slice(&pts_ns.to_be_bytes());
            header[13] = *flags;
            writer.write_all(&header).await?;
            if !data.is_empty() {
                writer.write_all(data).await?;
            }
        }
        IpcMessage::RequestKeyframe => {
            writer.write_all(&[IPC_TAG_REQUEST_KEYFRAME, 0, 0, 0, 0]).await?;
        }
        IpcMessage::Stop => {
            writer.write_all(&[IPC_TAG_STOP, 0, 0, 0, 0]).await?;
        }
        IpcMessage::ViewerClosed => {
            writer.write_all(&[IPC_TAG_VIEWER_CLOSED, 0, 0, 0, 0]).await?;
        }
        IpcMessage::Error(text) => {
            let bytes = text.as_bytes();
            let mut header = [0u8; 5];
            header[0] = IPC_TAG_ERROR;
            header[1..5].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
            writer.write_all(&header).await?;
            if !bytes.is_empty() {
                writer.write_all(bytes).await?;
            }
        }
    }
    writer.flush().await?;
    Ok(())
}

/// Read the next framed `IpcMessage`. Returns `Ok(None)` on clean EOF.
pub async fn read_ipc_msg<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<IpcMessage>> {
    let mut header = [0u8; 5];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::UnexpectedEof
                || e.kind() == std::io::ErrorKind::BrokenPipe =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e).context("failed reading IPC header"),
    }

    let tag = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_VIDEO_FRAME_LEN {
        bail!("incoming IPC payload too large ({len} > {MAX_VIDEO_FRAME_LEN})");
    }

    let mut payload = vec![0u8; len];
    if len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .context("failed reading IPC payload")?;
    }

    let msg = match tag {
        IPC_TAG_VIDEO_FRAME => {
            if payload.len() < 9 {
                bail!("IPC VideoFrame payload too short ({} < 9)", payload.len());
            }
            let mut bytes = Bytes::from(payload);
            let pts_ns = bytes.get_u64();
            let flags = bytes.get_u8();
            IpcMessage::VideoFrame {
                pts_ns,
                flags,
                data: bytes,
            }
        }
        IPC_TAG_REQUEST_KEYFRAME => IpcMessage::RequestKeyframe,
        IPC_TAG_STOP => IpcMessage::Stop,
        IPC_TAG_VIEWER_CLOSED => IpcMessage::ViewerClosed,
        IPC_TAG_ERROR => {
            let text = String::from_utf8(payload).context("IPC error message was not UTF-8")?;
            IpcMessage::Error(text)
        }
        other => bail!("unknown IPC message tag 0x{other:02x}"),
    };

    Ok(Some(msg))
}
