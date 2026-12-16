use crate::config::{ForceCodec, VideoConfig};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Video codecs supported by gander, ordered by default negotiation priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Av1,
    Hevc,
    H264,
}

/// Priority list for hardware codec negotiation.
pub const CODEC_PRIORITY: [Codec; 3] = [Codec::Av1, Codec::Hevc, Codec::H264];

/// Priority list when falling back to software codecs (H.264 first for lowest CPU usage).
pub const SW_FALLBACK_PRIORITY: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::Av1 => "av1",
            Codec::Hevc => "hevc",
            Codec::H264 => "h264",
        }
    }

    pub fn upper_name(self) -> &'static str {
        match self {
            Codec::Av1 => "AV1",
            Codec::Hevc => "HEVC",
            Codec::H264 => "H264",
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Codec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "av1" => Ok(Codec::Av1),
            "hevc" | "h265" => Ok(Codec::Hevc),
            "h264" | "avc" => Ok(Codec::H264),
            other => anyhow::bail!("unknown codec: '{other}'"),
        }
    }
}

/// A selected codec along with whether both ends use hardware acceleration (`hw = true`)
/// or software fallback (`hw = false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CodecChoice {
    pub codec: Codec,
    pub hw: bool,
}

impl CodecChoice {
    pub const fn hw(codec: Codec) -> Self {
        Self { codec, hw: true }
    }

    pub const fn sw(codec: Codec) -> Self {
        Self { codec, hw: false }
    }
}

impl fmt::Display for CodecChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let suffix = if self.hw { "HW" } else { "SW" };
        write!(f, "{}-{suffix}", self.codec.upper_name())
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Probed hardware and software GStreamer capabilities exchanged during the handshake.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub hw_encoders: Vec<Codec>,
    #[serde(default)]
    pub hw_decoders: Vec<Codec>,
    #[serde(default)]
    pub sw_encoders: Vec<Codec>,
    #[serde(default)]
    pub sw_decoders: Vec<Codec>,
    /// Advertised during the wire `Capabilities` handshake when this peer supports
    /// `ControlMessage::ShareTuning` (`/quality` and `/fps` requests from the viewer).
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_share_tuning: bool,
}

impl Capabilities {
    pub fn has_any_hw(&self) -> bool {
        !self.hw_encoders.is_empty() && !self.hw_decoders.is_empty()
    }
}

/// Result of directional negotiation (TX and RX negotiated independently).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NegotiatedCodecs {
    pub tx: Option<CodecChoice>,
    pub rx: Option<CodecChoice>,
}

impl NegotiatedCodecs {
    pub fn status_label(&self) -> String {
        let tx = self
            .tx
            .map(|c| c.to_string())
            .unwrap_or_else(|| "NONE".to_string());
        let rx = self
            .rx
            .map(|c| c.to_string())
            .unwrap_or_else(|| "NONE".to_string());
        format!("TX: {tx} | RX: {rx}")
    }
}

/// Negotiate TX (local -> remote) and RX (remote -> local) codecs independently.
pub fn negotiate(
    local: &Capabilities,
    remote: &Capabilities,
    video: &VideoConfig,
) -> NegotiatedCodecs {
    let tx = select_direction(
        &local.hw_encoders,
        &local.sw_encoders,
        &remote.hw_decoders,
        &remote.sw_decoders,
        video,
    );
    let rx = select_direction(
        &remote.hw_encoders,
        &remote.sw_encoders,
        &local.hw_decoders,
        &local.sw_decoders,
        video,
    );
    NegotiatedCodecs { tx, rx }
}

fn select_direction(
    sender_hw: &[Codec],
    sender_sw: &[Codec],
    receiver_hw: &[Codec],
    receiver_sw: &[Codec],
    video: &VideoConfig,
) -> Option<CodecChoice> {
    match video.force_codec {
        ForceCodec::Av1 => {
            if sender_hw.contains(&Codec::Av1) && receiver_hw.contains(&Codec::Av1) {
                return Some(CodecChoice::hw(Codec::Av1));
            }
            return None;
        }
        ForceCodec::Hevc => {
            if sender_hw.contains(&Codec::Hevc) && receiver_hw.contains(&Codec::Hevc) {
                return Some(CodecChoice::hw(Codec::Hevc));
            }
            return None;
        }
        ForceCodec::H264 => {
            if sender_hw.contains(&Codec::H264) && receiver_hw.contains(&Codec::H264) {
                return Some(CodecChoice::hw(Codec::H264));
            }
            return None;
        }
        ForceCodec::H264Sw => {
            let can_enc = sender_sw.contains(&Codec::H264) || sender_hw.contains(&Codec::H264);
            let can_dec = receiver_sw.contains(&Codec::H264) || receiver_hw.contains(&Codec::H264);
            if can_enc && can_dec {
                return Some(CodecChoice::sw(Codec::H264));
            }
            return None;
        }
        ForceCodec::Auto => {}
    }

    // Pass 1: Hardware-to-hardware according to strict priority [AV1, HEVC, H264].
    for codec in CODEC_PRIORITY {
        if sender_hw.contains(&codec) && receiver_hw.contains(&codec) {
            return Some(CodecChoice::hw(codec));
        }
    }

    // Pass 2: Software fallback if enabled (H.264 prioritized for minimal CPU overhead).
    if video.allow_sw_fallback {
        for codec in SW_FALLBACK_PRIORITY {
            let can_enc = sender_hw.contains(&codec) || sender_sw.contains(&codec);
            let can_dec = receiver_hw.contains(&codec) || receiver_sw.contains(&codec);
            if can_enc && can_dec {
                return Some(CodecChoice::sw(codec));
            }
        }
    }

    None
}

/// Produce a startup warning message whenever hardware encoders or decoders are missing locally.
pub fn missing_hw_warning(caps: &Capabilities) -> Option<String> {
    let missing_enc = caps.hw_encoders.is_empty();
    let missing_dec = caps.hw_decoders.is_empty();
    if !missing_enc && !missing_dec {
        return None;
    }

    let missing_part = match (missing_enc, missing_dec) {
        (true, true) => "hardware video encoders and decoders",
        (true, false) => "hardware video encoders",
        (false, true) => "hardware video decoders",
        (false, false) => unreachable!(),
    };

    let install_hint = if cfg!(target_os = "macos") {
        "Install GStreamer with VideoToolbox support (e.g., `brew install gstreamer`)."
    } else if cfg!(target_os = "windows") {
        "Install the official GStreamer MSVC complete runtime and up-to-date GPU drivers (Direct3D 12/11, Media Foundation, or NVENC/QSV/AMF plugins)."
    } else {
        "Install GStreamer VA-API plugins and Intel media driver (e.g., `sudo pacman -S gst-plugin-va intel-media-driver`)."
    };

    let sw_note = if !caps.sw_encoders.is_empty() || !caps.sw_decoders.is_empty() {
        " Software H.264 fallback is available, but hardware codecs are strongly recommended."
    } else {
        " No software fallback codecs (x264enc/openh264/avdec_h264) were detected either — screen sharing will be unavailable until codecs are installed."
    };

    Some(format!(
        "WARNING: Missing local {missing_part}. {install_hint}{sw_note}"
    ))
}
