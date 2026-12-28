use crate::bitrate::QualityPreset;
use crate::codec::{Capabilities, CodecChoice};
use anyhow::{Context, Result, bail};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

/// Application-Layer Protocol Negotiation identifier for gander over iroh QUIC.
pub const ALPN: &[u8] = b"gander/3";

/// Leading byte written on each opened bi-stream to identify its purpose.
pub const STREAM_CONTROL: u8 = 0x01;
pub const STREAM_VIDEO: u8 = 0x02;

/// Video frame bitflags.
pub const FRAME_FLAG_KEYFRAME: u8 = 0x01;

/// Packet tag for raw binary video frames (used on both QUIC datagrams and the video stream).
pub const VIDEO_FRAME_TAG: u8 = 0x07;
/// Binary header length: 1 byte tag + 8 byte seq + 8 byte pts_ns + 1 byte flags = 18 bytes.
pub const VIDEO_FRAME_HEADER_LEN: usize = 18;

pub const MAX_CONTROL_LEN: usize = 1024 * 1024; // 1 MiB
/// Stricter bound applied when peeking `PeerHello` from an unknown peer.
pub const MAX_UNAUTH_HELLO_LEN: usize = 8 * 1024; // 8 KiB
pub const MAX_VIDEO_FRAME_LEN: usize = 16 * 1024 * 1024; // 16 MiB

const TAG_HELLO: u8 = 0x01;
const TAG_CHAT_MSG: u8 = 0x02;
const TAG_ACK: u8 = 0x03;
const TAG_START_SHARE: u8 = 0x04;
const TAG_STOP_SHARE: u8 = 0x05;
const TAG_REQUEST_KEYFRAME: u8 = 0x06;
const TAG_SHARE_TUNING: u8 = 0x07;
const TAG_OFFER_SHARE: u8 = 0x08;
const TAG_ACCEPT_SHARE: u8 = 0x09;
const TAG_DECLINE_SHARE: u8 = 0x0A;
const TAG_RX_CODEC_FAILED: u8 = 0x0B;

/// Initial handshake payload exchanged on `STREAM_CONTROL` before opening `STREAM_VIDEO`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHello {
    pub caps: Capabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_token: Option<String>,
}

/// Reliable control & chat messages exchanged on `STREAM_CONTROL`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello(PeerHello),
    ChatMsg {
        id: Uuid,
        ts: u64,
        body: String,
    },
    Ack {
        id: Uuid,
        ts: u64,
    },
    /// Call-style screen-share ring sent by the prospective sharer before starting capture.
    OfferShare {
        codec: CodecChoice,
        fps: u32,
    },
    /// Callee accepted the pending `OfferShare` and is ready to receive video frames.
    AcceptShare,
    /// Callee declined the pending `OfferShare`.
    DeclineShare,
    /// Sharer started capture after `AcceptShare` and is transmitting video frames.
    StartShare {
        codec: CodecChoice,
        fps: u32,
        width: u32,
        height: u32,
    },
    /// Cancels a pending `OfferShare`, stops an active share, or ends viewing.
    StopShare,
    RequestKeyframe,
    /// Bidirectional session tuning request (`/quality` and/or `/fps`).
    /// `fps == Some(0)` resets framerate to `auto` (`config.video.fps`).
    ShareTuning {
        quality: Option<QualityPreset>,
        fps: Option<u32>,
    },
    /// Receiver's hardware decoder failed at startup so the sender can step down to the next
    /// compatible codec (or SW RX + 1080p downscale).
    RxCodecFailed {
        codec: CodecChoice,
    },
}

impl ControlMessage {
    fn tag(&self) -> u8 {
        match self {
            Self::Hello(_) => TAG_HELLO,
            Self::ChatMsg { .. } => TAG_CHAT_MSG,
            Self::Ack { .. } => TAG_ACK,
            Self::StartShare { .. } => TAG_START_SHARE,
            Self::StopShare => TAG_STOP_SHARE,
            Self::RequestKeyframe => TAG_REQUEST_KEYFRAME,
            Self::ShareTuning { .. } => TAG_SHARE_TUNING,
            Self::OfferShare { .. } => TAG_OFFER_SHARE,
            Self::AcceptShare => TAG_ACCEPT_SHARE,
            Self::DeclineShare => TAG_DECLINE_SHARE,
            Self::RxCodecFailed { .. } => TAG_RX_CODEC_FAILED,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct ChatPayload {
    id: Uuid,
    ts: u64,
    body: String,
}

#[derive(Serialize, Deserialize)]
struct AckPayload {
    id: Uuid,
    ts: u64,
}

#[derive(Serialize, Deserialize)]
struct OfferSharePayload {
    codec: CodecChoice,
    fps: u32,
}

#[derive(Serialize, Deserialize)]
struct StartSharePayload {
    codec: CodecChoice,
    fps: u32,
    width: u32,
    height: u32,
}

#[derive(Serialize, Deserialize)]
struct ShareTuningPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality: Option<QualityPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fps: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct RxCodecFailedPayload {
    codec: CodecChoice,
}

/// Write a framed `ControlMessage` as `[u8 tag][u32 be len][payload]`.
pub async fn write_control_msg<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &ControlMessage,
) -> Result<()> {
    let payload: Vec<u8> = match msg {
        ControlMessage::Hello(hello) => serde_json::to_vec(hello)?,
        ControlMessage::ChatMsg { id, ts, body } => serde_json::to_vec(&ChatPayload {
            id: *id,
            ts: *ts,
            body: body.clone(),
        })?,
        ControlMessage::Ack { id, ts } => serde_json::to_vec(&AckPayload { id: *id, ts: *ts })?,
        ControlMessage::OfferShare { codec, fps } => serde_json::to_vec(&OfferSharePayload {
            codec: *codec,
            fps: *fps,
        })?,
        ControlMessage::StartShare {
            codec,
            fps,
            width,
            height,
        } => serde_json::to_vec(&StartSharePayload {
            codec: *codec,
            fps: *fps,
            width: *width,
            height: *height,
        })?,
        ControlMessage::AcceptShare
        | ControlMessage::DeclineShare
        | ControlMessage::StopShare
        | ControlMessage::RequestKeyframe => Vec::new(),
        ControlMessage::ShareTuning { quality, fps } => serde_json::to_vec(&ShareTuningPayload {
            quality: *quality,
            fps: *fps,
        })?,
        ControlMessage::RxCodecFailed { codec } => {
            serde_json::to_vec(&RxCodecFailedPayload { codec: *codec })?
        }
    };

    if payload.len() > MAX_CONTROL_LEN {
        bail!(
            "control message payload too large ({} > {})",
            payload.len(),
            MAX_CONTROL_LEN
        );
    }

    let mut header = [0u8; 5];
    header[0] = msg.tag();
    header[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    writer.write_all(&header).await?;
    if !payload.is_empty() {
        writer.write_all(&payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Read the next framed `ControlMessage` with the standard `MAX_CONTROL_LEN` bound.
/// Returns `Ok(None)` on clean EOF.
pub async fn read_control_msg<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<ControlMessage>> {
    read_control_msg_bounded(reader, MAX_CONTROL_LEN).await
}

/// Initial allocation cap for incremental stream payload reads so a peer announcing a multi-MiB
/// length header and stalling cannot force an immediate multi-MiB allocation.
const INITIAL_READ_CAPACITY: usize = 64 * 1024;

async fn read_exact_incremental<R: AsyncRead + Unpin>(
    reader: &mut R,
    len: usize,
    ctx: &'static str,
) -> Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = Vec::with_capacity(len.min(INITIAL_READ_CAPACITY));
    let mut limited = reader.take(len as u64);
    limited.read_to_end(&mut buf).await.context(ctx)?;
    if buf.len() != len {
        bail!("{ctx}: unexpected EOF ({} < {len} bytes)", buf.len());
    }
    Ok(buf)
}

/// Read the next framed `ControlMessage` enforcing an explicit maximum payload size `max_len`.
pub async fn read_control_msg_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_len: usize,
) -> Result<Option<ControlMessage>> {
    let mut header = [0u8; 5];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("failed reading control header"),
    }

    let tag = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > max_len {
        bail!("incoming control message too large ({len} > {max_len})");
    }

    // Validate tag and zero-payload invariants before allocating or reading bytes.
    match tag {
        TAG_ACCEPT_SHARE | TAG_DECLINE_SHARE | TAG_STOP_SHARE | TAG_REQUEST_KEYFRAME => {
            if len != 0 {
                bail!("zero-payload control tag 0x{tag:02x} had unexpected length {len}");
            }
        }
        TAG_HELLO | TAG_CHAT_MSG | TAG_ACK | TAG_OFFER_SHARE | TAG_START_SHARE
        | TAG_SHARE_TUNING | TAG_RX_CODEC_FAILED => {}
        other => bail!("unknown control message tag 0x{other:02x}"),
    }

    let payload = read_exact_incremental(reader, len, "failed reading control payload").await?;

    let msg = match tag {
        TAG_HELLO => ControlMessage::Hello(serde_json::from_slice(&payload)?),
        TAG_CHAT_MSG => {
            let p: ChatPayload = serde_json::from_slice(&payload)?;
            ControlMessage::ChatMsg {
                id: p.id,
                ts: p.ts,
                body: p.body,
            }
        }
        TAG_ACK => {
            let p: AckPayload = serde_json::from_slice(&payload)?;
            ControlMessage::Ack { id: p.id, ts: p.ts }
        }
        TAG_OFFER_SHARE => {
            let p: OfferSharePayload = serde_json::from_slice(&payload)?;
            ControlMessage::OfferShare {
                codec: p.codec,
                fps: p.fps,
            }
        }
        TAG_ACCEPT_SHARE => ControlMessage::AcceptShare,
        TAG_DECLINE_SHARE => ControlMessage::DeclineShare,
        TAG_START_SHARE => {
            let p: StartSharePayload = serde_json::from_slice(&payload)?;
            ControlMessage::StartShare {
                codec: p.codec,
                fps: p.fps,
                width: p.width,
                height: p.height,
            }
        }
        TAG_STOP_SHARE => ControlMessage::StopShare,
        TAG_REQUEST_KEYFRAME => ControlMessage::RequestKeyframe,
        TAG_SHARE_TUNING => {
            let p: ShareTuningPayload = serde_json::from_slice(&payload)?;
            ControlMessage::ShareTuning {
                quality: p.quality,
                fps: p.fps,
            }
        }
        TAG_RX_CODEC_FAILED => {
            let p: RxCodecFailedPayload = serde_json::from_slice(&payload)?;
            ControlMessage::RxCodecFailed { codec: p.codec }
        }
        other => bail!("unknown control message tag 0x{other:02x}"),
    };

    Ok(Some(msg))
}

/// Encoded video frame transmitted over either a QUIC datagram (when `<= max_datagram_size`)
/// or the dedicated `STREAM_VIDEO` QUIC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub seq: u64,
    pub pts_ns: u64,
    pub flags: u8,
    pub data: Bytes,
}

impl VideoFrame {
    pub fn is_keyframe(&self) -> bool {
        (self.flags & FRAME_FLAG_KEYFRAME) != 0
    }

    pub fn encoded_len(&self) -> usize {
        VIDEO_FRAME_HEADER_LEN + self.data.len()
    }

    /// Encode into raw binary bytes suitable for a QUIC datagram or length-prefixed stream record.
    pub fn encode_bytes(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(self.encoded_len());
        buf.put_u8(VIDEO_FRAME_TAG);
        buf.put_u64(self.seq);
        buf.put_u64(self.pts_ns);
        buf.put_u8(self.flags);
        buf.put_slice(&self.data);
        buf.freeze()
    }

    /// Decode raw binary bytes received from a QUIC datagram or stream frame.
    pub fn decode_bytes(mut raw: Bytes) -> Result<Self> {
        if raw.len() < VIDEO_FRAME_HEADER_LEN {
            bail!(
                "video frame too short ({} < {})",
                raw.len(),
                VIDEO_FRAME_HEADER_LEN
            );
        }
        let tag = raw.get_u8();
        if tag != VIDEO_FRAME_TAG {
            bail!("invalid video frame tag 0x{tag:02x}");
        }
        let seq = raw.get_u64();
        let pts_ns = raw.get_u64();
        let flags = raw.get_u8();
        Ok(Self {
            seq,
            pts_ns,
            flags,
            data: raw,
        })
    }
}

/// Write a length-prefixed `VideoFrame` onto `STREAM_VIDEO`.
pub async fn write_video_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &VideoFrame,
) -> Result<()> {
    let encoded = frame.encode_bytes();
    if encoded.len() > MAX_VIDEO_FRAME_LEN {
        bail!(
            "video frame too large ({} > {})",
            encoded.len(),
            MAX_VIDEO_FRAME_LEN
        );
    }
    writer
        .write_all(&(encoded.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&encoded).await?;
    Ok(())
}

/// Read the next length-prefixed `VideoFrame` from `STREAM_VIDEO`. Returns `Ok(None)` on EOF.
pub async fn read_video_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<VideoFrame>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("failed reading video frame length"),
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_VIDEO_FRAME_LEN {
        bail!("incoming video frame too large ({len} > {MAX_VIDEO_FRAME_LEN})");
    }
    if len < VIDEO_FRAME_HEADER_LEN {
        bail!("video frame too short ({len} < {VIDEO_FRAME_HEADER_LEN})");
    }

    let buf = read_exact_incremental(reader, len, "failed reading video frame payload").await?;
    let frame = VideoFrame::decode_bytes(Bytes::from(buf))?;
    Ok(Some(frame))
}
