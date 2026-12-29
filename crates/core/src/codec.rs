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

/// A selected codec along with independent hardware/software flags for TX and RX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CodecChoice {
    pub codec: Codec,
    pub tx_hw: bool,
    pub rx_hw: bool,
}

impl CodecChoice {
    pub const fn new(codec: Codec, tx_hw: bool, rx_hw: bool) -> Self {
        Self {
            codec,
            tx_hw,
            rx_hw,
        }
    }

    pub const fn hw(codec: Codec) -> Self {
        Self::new(codec, true, true)
    }

    pub const fn sw(codec: Codec) -> Self {
        Self::new(codec, false, false)
    }

    pub const fn is_symmetric_hw(self) -> bool {
        self.tx_hw && self.rx_hw
    }

    pub const fn is_symmetric_sw(self) -> bool {
        !self.tx_hw && !self.rx_hw
    }
}

impl fmt::Display for CodecChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let suffix = match (self.tx_hw, self.rx_hw) {
            (true, true) => "HW",
            (false, false) => "SW",
            (true, false) => "HW->SW",
            (false, true) => "SW->HW",
        };
        write!(f, "{}-{suffix}", self.codec.upper_name())
    }
}

/// HEVC profile / chroma-format & bit-depth tier negotiated between TX and RX.
///
/// Ordered by `HEVC_PROFILE_PRIORITY`: when both peers support 8-bit 4:4:4 (`main-444`), prefer
/// it for crisp screen-shared text; otherwise fall back to universally supported 8-bit 4:2:0
/// (`main`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HevcProfile {
    #[serde(rename = "main")]
    Main,
    #[serde(rename = "main-10")]
    Main10,
    #[serde(rename = "main-444")]
    Main444,
    #[serde(rename = "main-444-10")]
    Main444_10,
}

/// Priority order when selecting a mutually supported HEVC profile.
pub const HEVC_PROFILE_PRIORITY: [HevcProfile; 4] = [
    HevcProfile::Main444,
    HevcProfile::Main,
    HevcProfile::Main10,
    HevcProfile::Main444_10,
];

impl HevcProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            HevcProfile::Main => "main",
            HevcProfile::Main10 => "main-10",
            HevcProfile::Main444 => "main-444",
            HevcProfile::Main444_10 => "main-444-10",
        }
    }

    pub fn from_gst_profile(s: &str) -> Option<Self> {
        match s.trim() {
            "main" => Some(HevcProfile::Main),
            "main-10" => Some(HevcProfile::Main10),
            "main-444" => Some(HevcProfile::Main444),
            "main-444-10" => Some(HevcProfile::Main444_10),
            _ => None,
        }
    }
}

impl fmt::Display for HevcProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HevcProfile {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_gst_profile(&s.to_ascii_lowercase())
            .ok_or_else(|| anyhow::anyhow!("unknown HEVC profile: '{s}'"))
    }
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
    /// Supported HEVC HW encoder profiles. Empty defaults to `[Main]` for older `gander/3` peers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hevc_enc_profiles: Vec<HevcProfile>,
    /// Supported HEVC HW decoder profiles. Empty defaults to `[Main]` for older `gander/3` peers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hevc_dec_profiles: Vec<HevcProfile>,
}

const DEFAULT_HEVC_PROFILES: [HevcProfile; 1] = [HevcProfile::Main];

impl Capabilities {
    pub fn has_any_hw(&self) -> bool {
        !self.hw_encoders.is_empty() && !self.hw_decoders.is_empty()
    }

    pub fn effective_hevc_enc_profiles(&self) -> &[HevcProfile] {
        if !self.hw_encoders.contains(&Codec::Hevc) {
            &[]
        } else if self.hevc_enc_profiles.is_empty() {
            &DEFAULT_HEVC_PROFILES
        } else {
            &self.hevc_enc_profiles
        }
    }

    pub fn effective_hevc_dec_profiles(&self) -> &[HevcProfile] {
        if !self.hw_decoders.contains(&Codec::Hevc) {
            &[]
        } else if self.hevc_dec_profiles.is_empty() {
            &DEFAULT_HEVC_PROFILES
        } else {
            &self.hevc_dec_profiles
        }
    }

    pub fn without_hw_encoders(&self, failed: &[Codec]) -> Self {
        let mut next = self.clone();
        next.hw_encoders.retain(|c| !failed.contains(c));
        if failed.contains(&Codec::Hevc) {
            next.hevc_enc_profiles.clear();
        }
        next
    }

    pub fn without_hw_decoders(&self, failed: &[Codec]) -> Self {
        let mut next = self.clone();
        next.hw_decoders.retain(|c| !failed.contains(c));
        if failed.contains(&Codec::Hevc) {
            next.hevc_dec_profiles.clear();
        }
        next
    }
}

/// Select the highest-priority mutually supported HEVC profile for `sender -> receiver`.
/// Returns `None` if either peer lacks HEVC HW support or their profile sets are disjoint.
pub fn negotiate_hevc_profile(
    sender: &Capabilities,
    receiver: &Capabilities,
) -> Option<HevcProfile> {
    negotiate_hevc_profile_slices(
        sender.effective_hevc_enc_profiles(),
        receiver.effective_hevc_dec_profiles(),
    )
}

fn negotiate_hevc_profile_slices(
    sender_profiles: &[HevcProfile],
    receiver_profiles: &[HevcProfile],
) -> Option<HevcProfile> {
    HEVC_PROFILE_PRIORITY
        .into_iter()
        .find(|p| sender_profiles.contains(p) && receiver_profiles.contains(p))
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
        local.effective_hevc_enc_profiles(),
        remote.effective_hevc_dec_profiles(),
        video,
    );
    let rx = select_direction(
        &remote.hw_encoders,
        &remote.sw_encoders,
        &local.hw_decoders,
        &local.sw_decoders,
        remote.effective_hevc_enc_profiles(),
        local.effective_hevc_dec_profiles(),
        video,
    );
    NegotiatedCodecs { tx, rx }
}

/// Return the ordered list of compatible TX codec choices from `local` to `remote`.
pub fn negotiate_tx_candidates(
    local: &Capabilities,
    remote: &Capabilities,
    video: &VideoConfig,
) -> Vec<CodecChoice> {
    select_direction_candidates(
        &local.hw_encoders,
        &local.sw_encoders,
        &remote.hw_decoders,
        &remote.sw_decoders,
        local.effective_hevc_enc_profiles(),
        remote.effective_hevc_dec_profiles(),
        video,
    )
}

#[allow(clippy::too_many_arguments)]
fn select_direction(
    sender_hw: &[Codec],
    sender_sw: &[Codec],
    receiver_hw: &[Codec],
    receiver_sw: &[Codec],
    sender_hevc: &[HevcProfile],
    receiver_hevc: &[HevcProfile],
    video: &VideoConfig,
) -> Option<CodecChoice> {
    select_direction_candidates(
        sender_hw,
        sender_sw,
        receiver_hw,
        receiver_sw,
        sender_hevc,
        receiver_hevc,
        video,
    )
    .into_iter()
    .next()
}

#[allow(clippy::too_many_arguments)]
fn select_direction_candidates(
    sender_hw: &[Codec],
    sender_sw: &[Codec],
    receiver_hw: &[Codec],
    receiver_sw: &[Codec],
    sender_hevc: &[HevcProfile],
    receiver_hevc: &[HevcProfile],
    video: &VideoConfig,
) -> Vec<CodecChoice> {
    match video.force_codec {
        ForceCodec::Av1 => {
            if sender_hw.contains(&Codec::Av1) && receiver_hw.contains(&Codec::Av1) {
                return vec![CodecChoice::hw(Codec::Av1)];
            }
            return Vec::new();
        }
        ForceCodec::Hevc => {
            if sender_hw.contains(&Codec::Hevc)
                && receiver_hw.contains(&Codec::Hevc)
                && negotiate_hevc_profile_slices(sender_hevc, receiver_hevc).is_some()
            {
                return vec![CodecChoice::hw(Codec::Hevc)];
            }
            return Vec::new();
        }
        ForceCodec::H264 => {
            if sender_hw.contains(&Codec::H264) && receiver_hw.contains(&Codec::H264) {
                return vec![CodecChoice::hw(Codec::H264)];
            }
            return Vec::new();
        }
        ForceCodec::H264Sw => {
            if sender_sw.contains(&Codec::H264) && receiver_sw.contains(&Codec::H264) {
                return vec![CodecChoice::sw(Codec::H264)];
            }
            return Vec::new();
        }
        ForceCodec::Auto => {}
    }

    let mut out = Vec::new();

    // Pass 1: Hardware-to-hardware according to strict priority [AV1, HEVC, H264].
    for codec in CODEC_PRIORITY {
        if sender_hw.contains(&codec) && receiver_hw.contains(&codec) {
            if codec == Codec::Hevc
                && negotiate_hevc_profile_slices(sender_hevc, receiver_hevc).is_none()
            {
                continue;
            }
            out.push(CodecChoice::hw(codec));
        }
    }

    // Pass 2 & 3: Software fallback if enabled (H.264 only — never auto-select asymmetric AV1/HEVC).
    if video.allow_sw_fallback {
        if sender_hw.contains(&Codec::H264) && receiver_sw.contains(&Codec::H264) {
            out.push(CodecChoice::new(Codec::H264, true, false));
        }
        if sender_sw.contains(&Codec::H264) && receiver_hw.contains(&Codec::H264) {
            out.push(CodecChoice::new(Codec::H264, false, true));
        }
        if sender_sw.contains(&Codec::H264) && receiver_sw.contains(&Codec::H264) {
            out.push(CodecChoice::sw(Codec::H264));
        }
    }

    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_profile_negotiates_common_tier_and_skips_disjoint_sets() {
        let sender_444 = Capabilities {
            hw_encoders: vec![Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::Hevc, Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
            hevc_enc_profiles: vec![HevcProfile::Main444, HevcProfile::Main],
            hevc_dec_profiles: vec![HevcProfile::Main444, HevcProfile::Main],
        };
        let rx_main_only = Capabilities {
            hw_encoders: vec![Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::Hevc, Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
            hevc_enc_profiles: vec![HevcProfile::Main],
            hevc_dec_profiles: vec![HevcProfile::Main],
        };
        let cfg = VideoConfig::default();

        // Both support 4:4:4 -> pick main-444.
        assert_eq!(
            negotiate_hevc_profile(&sender_444, &sender_444),
            Some(HevcProfile::Main444)
        );
        // 4:4:4 sender -> Main-only receiver -> negotiate Main (4:2:0).
        assert_eq!(
            negotiate_hevc_profile(&sender_444, &rx_main_only),
            Some(HevcProfile::Main)
        );
        assert_eq!(
            negotiate(&sender_444, &rx_main_only, &cfg).tx,
            Some(CodecChoice::hw(Codec::Hevc))
        );

        // Older peer omits profile fields -> defaults to [Main].
        let legacy_peer: Capabilities =
            serde_json::from_str(r#"{"hw_encoders":["hevc","h264"],"hw_decoders":["hevc","h264"]}"#)
                .unwrap();
        assert_eq!(legacy_peer.effective_hevc_enc_profiles(), &[HevcProfile::Main]);
        assert_eq!(legacy_peer.effective_hevc_dec_profiles(), &[HevcProfile::Main]);
        assert_eq!(
            negotiate_hevc_profile(&sender_444, &legacy_peer),
            Some(HevcProfile::Main)
        );

        // Disjoint HEVC profile sets -> skip HEVC and fall straight to H264-HW.
        let sender_only_444 = Capabilities {
            hw_encoders: vec![Codec::Hevc, Codec::H264],
            hw_decoders: vec![Codec::H264],
            sw_encoders: vec![Codec::H264],
            sw_decoders: vec![Codec::H264],
            hevc_enc_profiles: vec![HevcProfile::Main444],
            hevc_dec_profiles: Vec::new(),
        };
        assert_eq!(negotiate_hevc_profile(&sender_only_444, &rx_main_only), None);
        assert_eq!(
            negotiate(&sender_only_444, &rx_main_only, &cfg).tx,
            Some(CodecChoice::hw(Codec::H264))
        );
    }
}
