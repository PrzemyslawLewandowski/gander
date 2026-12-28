use crate::bitrate::{QualityPreset, TransportPath};
use crate::protocol::{FRAME_FLAG_KEYFRAME, MAX_VIDEO_FRAME_LEN};
use anyhow::{Context, Result, bail};
use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const IPC_TAG_VIDEO_FRAME: u8 = 0x01;
const IPC_TAG_REQUEST_KEYFRAME: u8 = 0x02;
const IPC_TAG_STOP: u8 = 0x03;
const IPC_TAG_VIEWER_CLOSED: u8 = 0x04;
const IPC_TAG_ERROR: u8 = 0x05;
const IPC_TAG_SET_TRANSPORT_PATH: u8 = 0x06;
const IPC_TAG_SET_QUALITY: u8 = 0x07;
const IPC_TAG_STREAM_INFO: u8 = 0x08;
const IPC_TAG_WORKER_STATS: u8 = 0x09;

const WORKER_STATS_PAYLOAD_LEN: usize = 59;

/// Active TX encode metadata reported from `gander-video-worker` to the TUI for `/stats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub target_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub path: TransportPath,
    pub quality: QualityPreset,
    pub rate_control: String,
}

/// Per-second pipeline telemetry reported from `gander-video-worker` to the TUI for `/stats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerStats {
    /// `true` for TX worker, `false` for RX worker.
    pub is_tx: bool,
    /// Measurement window duration in milliseconds.
    pub window_ms: u32,
    /// TX: frames emitted by capture source (`pwsrc`/`capsrc`). RX: frames read from IPC.
    pub stage_in_frames: u32,
    /// TX: frames entering encoder (`enc` sink). RX: frames entering decoder (`dec` sink).
    pub codec_in_frames: u32,
    /// TX: frames exiting encoder (`enc` src). RX: frames exiting decoder (`dec` src).
    pub codec_out_frames: u32,
    /// TX: frames pulled by `appsink`. RX: frames pushed cleanly to `appsrc`.
    pub sink_frames: u32,
    /// TX: frames dropped at `appsink -> IPC` channel. RX: `appsrc.push_buffer` errors.
    pub drop_count: u32,
    /// Keyframes observed in this window.
    pub keyframes: u32,
    /// Total encoded bytes in this window (TX appsink / RX IPC in).
    pub bytes: u64,
    /// Largest single encoded frame in bytes in this window.
    pub max_frame_bytes: u32,
    /// Average encode (TX) or decode (RX) latency in 0.1 ms units.
    pub codec_avg_ms_x10: u32,
    /// Max encode (TX) or decode (RX) latency in 0.1 ms units.
    pub codec_max_ms_x10: u32,
    /// Max inter-frame wall-clock gap in ms (TX: capture source; RX: post-decoder output).
    pub max_gap_ms: u32,
    /// TX: max IPC write stall in ms. RX: max `appsrc.push_buffer` stall in ms.
    pub max_io_ms: u32,
    /// TX: peak occupancy of `appsink -> IPC` channel (out of 32). RX: 0.
    pub ipc_queue_max: u16,
}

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
    SetTransportPath(TransportPath),
    SetQuality(QualityPreset),
    StreamInfo(StreamInfo),
    WorkerStats(WorkerStats),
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
            if bytes.len() > MAX_VIDEO_FRAME_LEN {
                bail!(
                    "IPC Error payload too large ({} > {MAX_VIDEO_FRAME_LEN})",
                    bytes.len()
                );
            }
            let mut header = [0u8; 5];
            header[0] = IPC_TAG_ERROR;
            header[1..5].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
            writer.write_all(&header).await?;
            if !bytes.is_empty() {
                writer.write_all(bytes).await?;
            }
        }
        IpcMessage::SetTransportPath(path) => {
            writer
                .write_all(&[IPC_TAG_SET_TRANSPORT_PATH, 0, 0, 0, 1, path.to_wire_u8()])
                .await?;
        }
        IpcMessage::SetQuality(preset) => {
            writer
                .write_all(&[IPC_TAG_SET_QUALITY, 0, 0, 0, 1, preset.to_wire_u8()])
                .await?;
        }
        IpcMessage::StreamInfo(info) => {
            let rc_bytes = info.rate_control.as_bytes();
            let payload_len = 22usize + rc_bytes.len();
            if payload_len > MAX_VIDEO_FRAME_LEN {
                bail!("IPC StreamInfo too large ({payload_len} > {MAX_VIDEO_FRAME_LEN})");
            }
            let mut header = [0u8; 27];
            header[0] = IPC_TAG_STREAM_INFO;
            header[1..5].copy_from_slice(&(payload_len as u32).to_be_bytes());
            header[5..9].copy_from_slice(&info.width.to_be_bytes());
            header[9..13].copy_from_slice(&info.height.to_be_bytes());
            header[13..17].copy_from_slice(&info.fps.to_be_bytes());
            header[17..21].copy_from_slice(&info.target_bitrate_kbps.to_be_bytes());
            header[21..25].copy_from_slice(&info.max_bitrate_kbps.to_be_bytes());
            header[25] = info.path.to_wire_u8();
            header[26] = info.quality.to_wire_u8();
            writer.write_all(&header).await?;
            if !rc_bytes.is_empty() {
                writer.write_all(rc_bytes).await?;
            }
        }
        IpcMessage::WorkerStats(s) => {
            let mut buf = [0u8; 5 + WORKER_STATS_PAYLOAD_LEN];
            buf[0] = IPC_TAG_WORKER_STATS;
            buf[1..5].copy_from_slice(&(WORKER_STATS_PAYLOAD_LEN as u32).to_be_bytes());
            buf[5] = u8::from(s.is_tx);
            buf[6..10].copy_from_slice(&s.window_ms.to_be_bytes());
            buf[10..14].copy_from_slice(&s.stage_in_frames.to_be_bytes());
            buf[14..18].copy_from_slice(&s.codec_in_frames.to_be_bytes());
            buf[18..22].copy_from_slice(&s.codec_out_frames.to_be_bytes());
            buf[22..26].copy_from_slice(&s.sink_frames.to_be_bytes());
            buf[26..30].copy_from_slice(&s.drop_count.to_be_bytes());
            buf[30..34].copy_from_slice(&s.keyframes.to_be_bytes());
            buf[34..42].copy_from_slice(&s.bytes.to_be_bytes());
            buf[42..46].copy_from_slice(&s.max_frame_bytes.to_be_bytes());
            buf[46..50].copy_from_slice(&s.codec_avg_ms_x10.to_be_bytes());
            buf[50..54].copy_from_slice(&s.codec_max_ms_x10.to_be_bytes());
            buf[54..58].copy_from_slice(&s.max_gap_ms.to_be_bytes());
            buf[58..62].copy_from_slice(&s.max_io_ms.to_be_bytes());
            buf[62..64].copy_from_slice(&s.ipc_queue_max.to_be_bytes());
            writer.write_all(&buf).await?;
        }
    }
    writer.flush().await?;
    Ok(())
}

fn validate_ipc_header(tag: u8, len: usize) -> Result<()> {
    if len > MAX_VIDEO_FRAME_LEN {
        bail!("incoming IPC payload too large ({len} > {MAX_VIDEO_FRAME_LEN})");
    }

    // Validate tag and payload-size invariants before allocating or reading payload bytes.
    match tag {
        IPC_TAG_REQUEST_KEYFRAME | IPC_TAG_STOP | IPC_TAG_VIEWER_CLOSED => {
            if len != 0 {
                bail!("zero-payload IPC tag 0x{tag:02x} had unexpected length {len}");
            }
        }
        IPC_TAG_SET_TRANSPORT_PATH | IPC_TAG_SET_QUALITY => {
            if len != 1 {
                bail!("IPC tag 0x{tag:02x} invalid payload len ({len} != 1)");
            }
        }
        IPC_TAG_WORKER_STATS => {
            if len != WORKER_STATS_PAYLOAD_LEN {
                bail!("IPC WorkerStats payload invalid len ({len} != {WORKER_STATS_PAYLOAD_LEN})");
            }
        }
        IPC_TAG_VIDEO_FRAME => {
            if len < 9 {
                bail!("IPC VideoFrame payload too short ({len} < 9)");
            }
        }
        IPC_TAG_STREAM_INFO => {
            if len < 22 {
                bail!("IPC StreamInfo payload too short ({len} < 22)");
            }
        }
        IPC_TAG_ERROR => {}
        other => bail!("unknown IPC message tag 0x{other:02x}"),
    }
    Ok(())
}

fn decode_ipc_payload(tag: u8, payload: Bytes) -> Result<IpcMessage> {
    let msg = match tag {
        IPC_TAG_VIDEO_FRAME => {
            if payload.len() < 9 {
                bail!("IPC VideoFrame payload too short ({} < 9)", payload.len());
            }
            let mut bytes = payload;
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
            let text = String::from_utf8(payload.to_vec())
                .context("IPC error message was not UTF-8")?;
            IpcMessage::Error(text)
        }
        IPC_TAG_SET_TRANSPORT_PATH => {
            if payload.len() != 1 {
                bail!(
                    "IPC SetTransportPath payload invalid len ({} != 1)",
                    payload.len()
                );
            }
            IpcMessage::SetTransportPath(TransportPath::from_wire_u8(payload[0])?)
        }
        IPC_TAG_SET_QUALITY => {
            if payload.len() != 1 {
                bail!("IPC SetQuality payload invalid len ({} != 1)", payload.len());
            }
            IpcMessage::SetQuality(QualityPreset::from_wire_u8(payload[0])?)
        }
        IPC_TAG_STREAM_INFO => {
            if payload.len() < 22 {
                bail!("IPC StreamInfo payload too short ({} < 22)", payload.len());
            }
            let width = u32::from_be_bytes(payload[0..4].try_into().unwrap());
            let height = u32::from_be_bytes(payload[4..8].try_into().unwrap());
            let fps = u32::from_be_bytes(payload[8..12].try_into().unwrap());
            let target_bitrate_kbps = u32::from_be_bytes(payload[12..16].try_into().unwrap());
            let max_bitrate_kbps = u32::from_be_bytes(payload[16..20].try_into().unwrap());
            let path = TransportPath::from_wire_u8(payload[20])?;
            let quality = QualityPreset::from_wire_u8(payload[21])?;
            let rate_control = String::from_utf8(payload[22..].to_vec())
                .context("IPC StreamInfo rate_control was not UTF-8")?;
            IpcMessage::StreamInfo(StreamInfo {
                width,
                height,
                fps,
                target_bitrate_kbps,
                max_bitrate_kbps,
                path,
                quality,
                rate_control,
            })
        }
        IPC_TAG_WORKER_STATS => {
            if payload.len() != WORKER_STATS_PAYLOAD_LEN {
                bail!(
                    "IPC WorkerStats payload invalid len ({} != {WORKER_STATS_PAYLOAD_LEN})",
                    payload.len()
                );
            }
            IpcMessage::WorkerStats(WorkerStats {
                is_tx: payload[0] != 0,
                window_ms: u32::from_be_bytes(payload[1..5].try_into().unwrap()),
                stage_in_frames: u32::from_be_bytes(payload[5..9].try_into().unwrap()),
                codec_in_frames: u32::from_be_bytes(payload[9..13].try_into().unwrap()),
                codec_out_frames: u32::from_be_bytes(payload[13..17].try_into().unwrap()),
                sink_frames: u32::from_be_bytes(payload[17..21].try_into().unwrap()),
                drop_count: u32::from_be_bytes(payload[21..25].try_into().unwrap()),
                keyframes: u32::from_be_bytes(payload[25..29].try_into().unwrap()),
                bytes: u64::from_be_bytes(payload[29..37].try_into().unwrap()),
                max_frame_bytes: u32::from_be_bytes(payload[37..41].try_into().unwrap()),
                codec_avg_ms_x10: u32::from_be_bytes(payload[41..45].try_into().unwrap()),
                codec_max_ms_x10: u32::from_be_bytes(payload[45..49].try_into().unwrap()),
                max_gap_ms: u32::from_be_bytes(payload[49..53].try_into().unwrap()),
                max_io_ms: u32::from_be_bytes(payload[53..57].try_into().unwrap()),
                ipc_queue_max: u16::from_be_bytes(payload[57..59].try_into().unwrap()),
            })
        }
        other => bail!("unknown IPC message tag 0x{other:02x}"),
    };
    Ok(msg)
}

/// Cancel-safe buffered reader for framed [`IpcMessage`] values.
///
/// Unlike [`read_ipc_msg`], partial header and payload bytes persist in an internal buffer across
/// `.await` points so `read_msg` can be safely polled inside `tokio::select!` without corrupting
/// stream framing when another branch wins.
pub struct IpcReader<R> {
    reader: R,
    buf: BytesMut,
}

impl<R: AsyncRead + Unpin> IpcReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: BytesMut::with_capacity(4096),
        }
    }

    /// Read the next framed `IpcMessage`. Returns `Ok(None)` on clean EOF.
    ///
    /// Cancel-safe: dropping the returned future preserves all already-read bytes.
    pub async fn read_msg(&mut self) -> Result<Option<IpcMessage>> {
        loop {
            if self.buf.len() >= 5 {
                let tag = self.buf[0];
                let len = u32::from_be_bytes([
                    self.buf[1],
                    self.buf[2],
                    self.buf[3],
                    self.buf[4],
                ]) as usize;
                validate_ipc_header(tag, len)?;

                let frame_len = 5 + len;
                if self.buf.len() >= frame_len {
                    self.buf.advance(5);
                    let payload = self.buf.split_to(len).freeze();
                    return decode_ipc_payload(tag, payload).map(Some);
                }

                // Grow incrementally (capped at 64 KiB per reserve) so a spoofed header cannot
                // trigger an upfront 16 MiB allocation before payload bytes actually arrive.
                let needed = frame_len - self.buf.len();
                let spare = self.buf.capacity() - self.buf.len();
                if spare < needed.min(4096) {
                    self.buf.reserve(needed.min(64 * 1024));
                }
            } else if self.buf.capacity() - self.buf.len() < 64 {
                self.buf.reserve(4096);
            }

            match self.reader.read_buf(&mut self.buf).await {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    bail!(
                        "failed reading IPC message: unexpected EOF with {} partial bytes",
                        self.buf.len()
                    );
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe && self.buf.is_empty() => {
                    return Ok(None);
                }
                Err(e) => return Err(e).context("failed reading IPC stream"),
            }
        }
    }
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
    validate_ipc_header(tag, len)?;

    let mut payload = Vec::with_capacity(len.min(64 * 1024));
    if len > 0 {
        let mut limited = reader.take(len as u64);
        limited
            .read_to_end(&mut payload)
            .await
            .context("failed reading IPC payload")?;
        if payload.len() != len {
            bail!(
                "failed reading IPC payload: unexpected EOF ({} < {len} bytes)",
                payload.len()
            );
        }
    }

    decode_ipc_payload(tag, Bytes::from(payload)).map(Some)
}
