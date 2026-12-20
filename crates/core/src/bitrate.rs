use crate::codec::{Codec, CodecChoice};
use crate::net::ConnState;
use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Active network transport path used to bound adaptive bitrate ceilings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportPath {
    #[default]
    DirectP2p,
    Relay,
}

impl TransportPath {
    pub fn as_str(self) -> &'static str {
        match self {
            TransportPath::DirectP2p => "p2p",
            TransportPath::Relay => "relay",
        }
    }

    pub fn to_wire_u8(self) -> u8 {
        match self {
            TransportPath::DirectP2p => 0,
            TransportPath::Relay => 1,
        }
    }

    pub fn from_wire_u8(v: u8) -> anyhow::Result<Self> {
        match v {
            0 => Ok(TransportPath::DirectP2p),
            1 => Ok(TransportPath::Relay),
            other => bail!("invalid TransportPath wire byte {other}"),
        }
    }
}

impl From<ConnState> for TransportPath {
    fn from(state: ConnState) -> Self {
        match state {
            ConnState::DirectP2p => TransportPath::DirectP2p,
            ConnState::Relay | ConnState::Offline => TransportPath::Relay,
        }
    }
}

impl fmt::Display for TransportPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TransportPath {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "p2p" | "direct" | "directp2p" => Ok(TransportPath::DirectP2p),
            "relay" => Ok(TransportPath::Relay),
            other => bail!("invalid transport path '{other}' (expected 'p2p' or 'relay')"),
        }
    }
}

/// Session-only quality multiplier applied on top of automatic adaptive bitrate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityPreset {
    Low,
    #[default]
    Auto,
    High,
}

impl QualityPreset {
    pub fn multiplier(self) -> f64 {
        match self {
            QualityPreset::Low => 0.5,
            QualityPreset::Auto => 1.0,
            QualityPreset::High => 1.5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            QualityPreset::Low => "low",
            QualityPreset::Auto => "auto",
            QualityPreset::High => "high",
        }
    }

    pub fn to_wire_u8(self) -> u8 {
        match self {
            QualityPreset::Low => 0,
            QualityPreset::Auto => 1,
            QualityPreset::High => 2,
        }
    }

    pub fn from_wire_u8(v: u8) -> anyhow::Result<Self> {
        match v {
            0 => Ok(QualityPreset::Low),
            1 => Ok(QualityPreset::Auto),
            2 => Ok(QualityPreset::High),
            other => bail!("invalid QualityPreset wire byte {other}"),
        }
    }
}

impl fmt::Display for QualityPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for QualityPreset {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(QualityPreset::Low),
            "auto" | "normal" | "default" => Ok(QualityPreset::Auto),
            "high" => Ok(QualityPreset::High),
            other => bail!("invalid quality preset '{other}' (expected 'low', 'auto', or 'high')"),
        }
    }
}

/// Minimum and maximum user-selectable `/fps` values.
pub const MIN_USER_FPS: u32 = 5;
pub const MAX_USER_FPS: u32 = 120;

const REF_PIXELS_1080P: f64 = 1920.0 * 1080.0;
const HW_BASE_1080P60_HEVC_KBPS: f64 = 8_000.0;
const HW_MIN_KBPS: u32 = 1_500;
const HW_P2P_MAX_KBPS: u32 = 30_000;
const HW_RELAY_MAX_KBPS: u32 = 6_000;

const SW_BASE_1080P24_KBPS: f64 = 4_000.0;
const SW_MIN_KBPS: u32 = 1_000;
const SW_P2P_MAX_KBPS: u32 = 6_000;
const SW_RELAY_MAX_KBPS: u32 = 3_000;

/// Inputs used to calculate an automatic target and peak bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateInput {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: CodecChoice,
    pub path: TransportPath,
    pub quality: QualityPreset,
}

/// Computed encoder target and peak bitrates in kbps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitratePlan {
    /// Target average/VBR bitrate in kbps.
    pub target_kbps: u32,
    /// Peak bitrate ceiling in kbps for VBR/QVBR encoders (`max-bitrate`).
    pub max_kbps: u32,
}

fn round_to_100(kbps: f64) -> u32 {
    ((kbps / 100.0).round().max(0.0) as u32).saturating_mul(100)
}

/// Compute adaptive target and peak bitrates from capture geometry, framerate, codec,
/// network transport path, and optional session quality multiplier.
///
/// Uses sub-linear scaling (`pixels^0.75 * fps^0.5`) so 1080p, 1440p, and 4K maintain
/// consistent text crispness under quality-targeted VBR (`QVBR`/`VBR`) without exploding
/// bandwidth on high-DPI displays or relayed links.
pub fn compute_bitrate(input: BitrateInput) -> BitratePlan {
    let pixels = if input.width > 0 && input.height > 0 {
        (input.width as f64) * (input.height as f64)
    } else {
        REF_PIXELS_1080P
    };
    let pixel_scale = (pixels / REF_PIXELS_1080P).powf(0.75);
    let q_mult = input.quality.multiplier();

    if input.codec.tx_hw {
        let fps = input.fps.clamp(1, 240) as f64;
        let fps_scale = (fps / 60.0).powf(0.5);
        let codec_factor = match input.codec.codec {
            Codec::Av1 => 0.80,
            Codec::Hevc => 1.00,
            Codec::H264 => 1.30,
        };
        let ceiling = match input.path {
            TransportPath::DirectP2p => HW_P2P_MAX_KBPS,
            TransportPath::Relay => HW_RELAY_MAX_KBPS,
        };
        let raw_target = HW_BASE_1080P60_HEVC_KBPS * pixel_scale * fps_scale * codec_factor * q_mult;
        let target_kbps = round_to_100(raw_target).clamp(HW_MIN_KBPS, ceiling);
        let max_kbps = round_to_100((target_kbps as f64) * 1.25).clamp(target_kbps, ceiling);
        BitratePlan {
            target_kbps,
            max_kbps,
        }
    } else {
        let fps = input.fps.clamp(1, 60) as f64;
        let fps_scale = (fps / 24.0).powf(0.5);
        let ceiling = match input.path {
            TransportPath::DirectP2p => SW_P2P_MAX_KBPS,
            TransportPath::Relay => SW_RELAY_MAX_KBPS,
        };
        let raw_target = SW_BASE_1080P24_KBPS * pixel_scale * fps_scale * q_mult;
        let target_kbps = round_to_100(raw_target).clamp(SW_MIN_KBPS, ceiling);
        BitratePlan {
            target_kbps,
            max_kbps: target_kbps,
        }
    }
}

/// Compute a 2-second keyframe interval (GOP size in frames) clamped to safe encoder bounds.
pub fn gop_size_for_fps(fps: u32) -> u32 {
    fps.saturating_mul(2).clamp(24, 240)
}
